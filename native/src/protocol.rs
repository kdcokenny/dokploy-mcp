use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

use crate::api::{ApiClient, ApiError};
use crate::config::Config;
use crate::redact::redact_sensitive;
use crate::schema::validate_tool_input;
use crate::tool::{
    find_enabled_tool, is_tool_enabled, parse_schema, ToolDefinition, GENERATED_TOOLS,
};

const MAX_MESSAGE_SIZE: usize = 10 * 1024 * 1024;
const CALL_QUEUE_CAPACITY: usize = 16;
const CALL_WORKERS: usize = 2;
const LATEST_LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    LATEST_LEGACY_PROTOCOL_VERSION,
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
    "2024-10-07",
];

enum LineRead {
    EndOfFile,
    Message,
    TooLarge,
}

struct CallJob {
    id: Value,
    input: Value,
    key: String,
    tool: &'static ToolDefinition,
}

struct CallExecutor {
    api: ApiClient,
    redact_env: bool,
    redact_fields: Vec<String>,
}

struct CallResponse {
    body: Value,
    is_error: bool,
}

#[derive(Default)]
struct CallState {
    active: HashSet<String>,
    cancelled: HashSet<String>,
}

pub struct Server {
    config: Config,
    api: ApiClient,
    initialized: bool,
}

impl Server {
    pub fn new(config: Config) -> Result<Self, String> {
        let api = ApiClient::new(&config)?;
        Ok(Self {
            config,
            api,
            initialized: false,
        })
    }

    pub fn run<R: BufRead, W: Write + Send>(
        &mut self,
        mut input: R,
        output: &mut W,
    ) -> Result<(), String> {
        let output = Arc::new(Mutex::new(output));
        let call_state = Arc::new(Mutex::new(CallState::default()));
        let executor = Arc::new(CallExecutor {
            api: self.api.clone(),
            redact_env: self.config.redact_env,
            redact_fields: self.config.redact_fields.clone(),
        });
        let (call_sender, call_receiver) = mpsc::sync_channel(CALL_QUEUE_CAPACITY);
        let call_receiver = Arc::new(Mutex::new(call_receiver));

        thread::scope(|scope| -> Result<(), String> {
            for _ in 0..CALL_WORKERS {
                let receiver = Arc::clone(&call_receiver);
                let worker_output = Arc::clone(&output);
                let worker_state = Arc::clone(&call_state);
                let worker_executor = Arc::clone(&executor);
                scope.spawn(move || {
                    run_call_worker(receiver, worker_output, worker_state, worker_executor);
                });
            }

            let mut line = Vec::with_capacity(4096);
            loop {
                match read_bounded_line(&mut input, &mut line)? {
                    LineRead::EndOfFile => break,
                    LineRead::TooLarge => {
                        let mut output = lock(&output, "stdout")?;
                        write_error(
                            &mut **output,
                            &Value::Null,
                            -32600,
                            "Request exceeds maximum size",
                        )?;
                        continue;
                    }
                    LineRead::Message => {}
                }

                let parsed = serde_json::from_slice::<Value>(&line);
                if line.capacity() > 64 * 1024 {
                    line = Vec::with_capacity(4096);
                }
                let message = match parsed {
                    Ok(message) => message,
                    Err(_) => {
                        let mut output = lock(&output, "stdout")?;
                        write_error(&mut **output, &Value::Null, -32700, "Parse error")?;
                        continue;
                    }
                };

                if is_cancellation_notification(&message) {
                    record_cancellation(&message, &call_state)?;
                    continue;
                }
                if self.initialized && is_tools_call_request(&message) {
                    self.queue_tools_call(&message, &call_sender, &call_state, &output)?;
                    continue;
                }

                let mut output = lock(&output, "stdout")?;
                self.handle_message(message, &mut **output)?;
            }

            drop(call_sender);
            Ok(())
        })
    }

    fn handle_message<W: Write>(&mut self, message: Value, output: &mut W) -> Result<(), String> {
        let Some(object) = message.as_object() else {
            return write_error(output, &Value::Null, -32600, "Invalid Request");
        };

        // We do not issue server-to-client requests, so valid client responses
        // have nothing to correlate and can be safely ignored.
        if !object.contains_key("method")
            && object.contains_key("id")
            && (object.contains_key("result") || object.contains_key("error"))
        {
            return Ok(());
        }

        let is_notification = !object.contains_key("id");
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || object.get("method").and_then(Value::as_str).is_none()
        {
            return write_error(output, &Value::Null, -32600, "Invalid Request");
        }

        let method = object
            .get("method")
            .and_then(Value::as_str)
            .expect("checked above");
        let params = object.get("params");

        if is_notification {
            self.handle_notification(method);
            return Ok(());
        }

        let id = object.get("id").expect("request id exists");
        if !(id.is_string() || id.is_i64() || id.is_u64()) {
            return write_error(output, &Value::Null, -32600, "Invalid Request");
        }

        match method {
            "initialize" => self.handle_initialize(id, params, output),
            "ping" => write_result(output, id, &json!({})),
            _ if !self.initialized => {
                write_error(output, id, -32600, "Server has not been initialized")
            }
            "tools/list" => self.handle_tools_list(id, params, output),
            "tools/call" => self.handle_tools_call(id, params, output),
            _ => write_error(output, id, -32601, "Method not found"),
        }
    }

    fn handle_notification(&mut self, method: &str) {
        if method == "notifications/initialized" {
            self.initialized = true;
        }
        // Cancellation and unknown notifications intentionally receive no
        // response. Calls are synchronous, so an in-flight cancellation cannot
        // be observed until that call finishes.
    }

    fn handle_initialize<W: Write>(
        &mut self,
        id: &Value,
        params: Option<&Value>,
        output: &mut W,
    ) -> Result<(), String> {
        if self.initialized {
            return write_error(output, id, -32600, "Server is already initialized");
        }
        let Some(params) = params.and_then(Value::as_object) else {
            return write_error(output, id, -32602, "Invalid initialize parameters");
        };
        let Some(requested_version) = params.get("protocolVersion").and_then(Value::as_str) else {
            return write_error(output, id, -32602, "protocolVersion is required");
        };
        if !params.get("capabilities").is_some_and(Value::is_object)
            || !params.get("clientInfo").is_some_and(Value::is_object)
        {
            return write_error(
                output,
                id,
                -32602,
                "capabilities and clientInfo are required",
            );
        }

        let protocol_version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested_version) {
            requested_version
        } else {
            LATEST_LEGACY_PROTOCOL_VERSION
        };
        self.initialized = true;
        write_result(
            output,
            id,
            &json!({
                "protocolVersion": protocol_version,
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {
                    "name": "dokploy",
                    "version": env!("DOKPLOY_PACKAGE_VERSION")
                }
            }),
        )
    }

    fn handle_tools_list<W: Write>(
        &self,
        id: &Value,
        params: Option<&Value>,
        output: &mut W,
    ) -> Result<(), String> {
        if let Some(params) = params {
            let Some(params) = params.as_object() else {
                return write_error(output, id, -32602, "Invalid tools/list parameters");
            };
            if let Some(cursor) = params.get("cursor") {
                if !cursor.is_string() {
                    return write_error(output, id, -32602, "cursor must be a string");
                }
            }
        }

        write!(output, "{{\"jsonrpc\":\"2.0\",\"id\":").map_err(write_failure)?;
        serde_json::to_writer(&mut *output, id).map_err(write_failure)?;
        write!(output, ",\"result\":{{\"tools\":[").map_err(write_failure)?;

        let mut first = true;
        for tool in GENERATED_TOOLS {
            if !is_tool_enabled(tool, &self.config.enabled_tags) {
                continue;
            }
            if !first {
                output.write_all(b",").map_err(write_failure)?;
            }
            output
                .write_all(tool.list_json.as_bytes())
                .map_err(write_failure)?;
            first = false;
        }
        output.write_all(b"]}}\n").map_err(write_failure)?;
        output.flush().map_err(write_failure)
    }

    fn handle_tools_call<W: Write>(
        &self,
        id: &Value,
        params: Option<&Value>,
        output: &mut W,
    ) -> Result<(), String> {
        let Some(job) = self.prepare_tool_call(id, params, output)? else {
            return Ok(());
        };
        let response = execute_tool_call(
            &self.api,
            self.config.redact_env,
            &self.config.redact_fields,
            job.tool,
            job.input,
        );
        write_tool_content(output, id, &response.body, response.is_error)
    }

    fn prepare_tool_call<W: Write>(
        &self,
        id: &Value,
        params: Option<&Value>,
        output: &mut W,
    ) -> Result<Option<CallJob>, String> {
        let Some(params) = params.and_then(Value::as_object) else {
            write_error(output, id, -32602, "Invalid tools/call parameters")?;
            return Ok(None);
        };
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            write_error(output, id, -32602, "Tool name is required")?;
            return Ok(None);
        };
        let Some(tool) = find_enabled_tool(name, &self.config.enabled_tags) else {
            write_plain_tool_error(
                output,
                id,
                &format!("MCP error -32602: Tool {name} not found"),
            )?;
            return Ok(None);
        };
        let Some(arguments) = params.get("arguments").cloned() else {
            write_plain_tool_error(
                output,
                id,
                &format!(
                    "MCP error -32602: Input validation error: Invalid arguments for tool {}: [\n  {{\n    \"expected\": \"object\",\n    \"code\": \"invalid_type\",\n    \"path\": [],\n    \"message\": \"Invalid input: expected object, received undefined\"\n  }}\n]",
                    tool.name
                ),
            )?;
            return Ok(None);
        };
        if !arguments.is_object() {
            write_error(output, id, -32602, "Tool arguments must be an object")?;
            return Ok(None);
        }

        let schema = match parse_schema(tool) {
            Ok(schema) => schema,
            Err(error) => {
                write_error(output, id, -32603, &error)?;
                return Ok(None);
            }
        };
        let input = match validate_tool_input(&arguments, &schema) {
            Ok(input) => input,
            Err(error) => {
                write_tool_error(
                    output,
                    id,
                    "Input validation error",
                    &format!("Invalid arguments for tool {}: {error}", tool.name),
                )?;
                return Ok(None);
            }
        };

        Ok(Some(CallJob {
            id: id.clone(),
            input,
            key: request_key(id).expect("request id was validated by the dispatcher"),
            tool,
        }))
    }

    fn queue_tools_call<W: Write + Send>(
        &self,
        message: &Value,
        sender: &SyncSender<CallJob>,
        state: &Arc<Mutex<CallState>>,
        output: &Arc<Mutex<&mut W>>,
    ) -> Result<(), String> {
        let object = message
            .as_object()
            .expect("tools/call request was validated as an object");
        let id = object.get("id").expect("tools/call request has an id");
        let job = {
            let mut output = lock(output, "stdout")?;
            self.prepare_tool_call(id, object.get("params"), &mut **output)?
        };
        let Some(job) = job else {
            return Ok(());
        };

        lock(state, "call state")?.active.insert(job.key.clone());
        match sender.try_send(job) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(job)) => {
                lock(state, "call state")?.active.remove(&job.key);
                let mut output = lock(output, "stdout")?;
                write_tool_error(
                    &mut **output,
                    &job.id,
                    "Dokploy MCP server is busy",
                    "Too many tool calls are already queued",
                )
            }
            Err(TrySendError::Disconnected(job)) => {
                lock(state, "call state")?.active.remove(&job.key);
                Err("Tool-call worker queue disconnected".to_string())
            }
        }
    }
}

fn is_tools_call_request(message: &Value) -> bool {
    let Some(object) = message.as_object() else {
        return false;
    };
    object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && object.get("method").and_then(Value::as_str) == Some("tools/call")
        && object.get("id").and_then(request_key).is_some()
}

fn is_cancellation_notification(message: &Value) -> bool {
    let Some(object) = message.as_object() else {
        return false;
    };
    !object.contains_key("id")
        && object.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && object.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
}

fn record_cancellation(message: &Value, state: &Arc<Mutex<CallState>>) -> Result<(), String> {
    let Some(key) = message
        .get("params")
        .and_then(Value::as_object)
        .and_then(|params| params.get("requestId"))
        .and_then(request_key)
    else {
        return Ok(());
    };
    let mut state = lock(state, "call state")?;
    if state.active.contains(&key) {
        state.cancelled.insert(key);
    }
    Ok(())
}

fn request_key(id: &Value) -> Option<String> {
    if let Some(id) = id.as_str() {
        return Some(format!("s:{id}"));
    }
    if id.is_i64() || id.is_u64() {
        return Some(format!("n:{id}"));
    }
    None
}

fn run_call_worker<W: Write + Send>(
    receiver: Arc<Mutex<Receiver<CallJob>>>,
    output: Arc<Mutex<&mut W>>,
    state: Arc<Mutex<CallState>>,
    executor: Arc<CallExecutor>,
) {
    loop {
        let job = {
            let receiver = match receiver.lock() {
                Ok(receiver) => receiver,
                Err(_) => {
                    eprintln!("Dokploy MCP tool-call receiver lock was poisoned");
                    return;
                }
            };
            match receiver.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };

        let response = execute_tool_call(
            &executor.api,
            executor.redact_env,
            &executor.redact_fields,
            job.tool,
            job.input,
        );
        let mut state = match state.lock() {
            Ok(state) => state,
            Err(_) => {
                eprintln!("Dokploy MCP call-state lock was poisoned");
                return;
            }
        };
        state.active.remove(&job.key);
        if state.cancelled.remove(&job.key) {
            continue;
        }
        let mut output = match output.lock() {
            Ok(output) => output,
            Err(_) => {
                eprintln!("Dokploy MCP stdout lock was poisoned");
                return;
            }
        };
        if let Err(error) =
            write_tool_content(&mut **output, &job.id, &response.body, response.is_error)
        {
            eprintln!("Dokploy MCP could not write a tool response: {error}");
            return;
        }
    }
}

fn execute_tool_call(
    api: &ApiClient,
    redact_env: bool,
    redact_fields: &[String],
    tool: &ToolDefinition,
    input: Value,
) -> CallResponse {
    match api.call(tool, &input) {
        Ok(data) => {
            let data = if redact_env {
                redact_sensitive(&data, redact_fields)
            } else {
                data
            };
            let mut body = serde_json::Map::new();
            body.insert("success".to_string(), Value::Bool(true));
            body.insert(
                "message".to_string(),
                Value::String(format!("{} completed successfully", tool.name)),
            );
            if !data.is_null() {
                body.insert("data".to_string(), data);
            }
            CallResponse {
                body: Value::Object(body),
                is_error: false,
            }
        }
        Err(error) => format_api_error(tool, error),
    }
}

fn format_api_error(tool: &ToolDefinition, error: ApiError) -> CallResponse {
    eprintln!("Dokploy tool {} failed: {}", tool.name, error.message);
    let body = if error
        .status
        .is_some_and(|status| status == reqwest::StatusCode::UNAUTHORIZED)
    {
        json!({
            "success": false,
            "error": format!("Authentication failed for {}", tool.name),
            "details": "Please check your DOKPLOY_API_KEY configuration"
        })
    } else if error
        .status
        .is_some_and(|status| status == reqwest::StatusCode::NOT_FOUND)
    {
        json!({
            "success": false,
            "error": "Resource not found",
            "details": format!("The requested resource for {} could not be found", tool.name)
        })
    } else {
        json!({
            "success": false,
            "error": format!("Failed to execute {}", tool.name),
            "details": format!("Error: {}", error.message)
        })
    };
    CallResponse {
        body,
        is_error: true,
    }
}

fn lock<'a, T>(
    mutex: &'a Mutex<T>,
    description: &str,
) -> Result<std::sync::MutexGuard<'a, T>, String> {
    mutex
        .lock()
        .map_err(|_| format!("Dokploy MCP {description} lock was poisoned"))
}

fn write_result<W: Write>(output: &mut W, id: &Value, result: &Value) -> Result<(), String> {
    write_json(
        output,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }),
    )
}

fn write_error<W: Write>(
    output: &mut W,
    id: &Value,
    code: i64,
    message: &str,
) -> Result<(), String> {
    write_json(
        output,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message
            }
        }),
    )
}

fn write_tool_error<W: Write>(
    output: &mut W,
    id: &Value,
    message: &str,
    details: &str,
) -> Result<(), String> {
    write_tool_content(
        output,
        id,
        &json!({
            "success": false,
            "error": message,
            "details": details
        }),
        true,
    )
}

fn write_plain_tool_error<W: Write>(
    output: &mut W,
    id: &Value,
    message: &str,
) -> Result<(), String> {
    write_result(
        output,
        id,
        &json!({
            "content": [{"type": "text", "text": message}],
            "isError": true
        }),
    )
}

fn write_tool_content<W: Write>(
    output: &mut W,
    id: &Value,
    body: &Value,
    is_error: bool,
) -> Result<(), String> {
    let text = serde_json::to_string_pretty(body)
        .map_err(|error| format!("Failed to serialize tool response: {error}"))?;
    let mut result = serde_json::Map::new();
    result.insert(
        "content".to_string(),
        json!([{"type": "text", "text": text}]),
    );
    if is_error {
        result.insert("isError".to_string(), Value::Bool(true));
    }
    write_result(output, id, &Value::Object(result))
}

fn read_bounded_line<R: BufRead>(input: &mut R, line: &mut Vec<u8>) -> Result<LineRead, String> {
    read_bounded_line_with_limit(input, line, MAX_MESSAGE_SIZE)
}

fn read_bounded_line_with_limit<R: BufRead>(
    input: &mut R,
    line: &mut Vec<u8>,
    limit: usize,
) -> Result<LineRead, String> {
    line.clear();
    let mut limited = (&mut *input).take((limit + 2) as u64);
    let read = limited
        .read_until(b'\n', line)
        .map_err(|error| format!("Failed to read stdin: {error}"))?;
    if read == 0 {
        return Ok(LineRead::EndOfFile);
    }

    let terminated = line.last() == Some(&b'\n');
    if !terminated && line.len() > limit {
        discard_through_newline(input)?;
        *line = Vec::with_capacity(4096);
        return Ok(LineRead::TooLarge);
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    if line.len() > limit {
        *line = Vec::with_capacity(4096);
        return Ok(LineRead::TooLarge);
    }
    Ok(LineRead::Message)
}

fn discard_through_newline<R: BufRead>(input: &mut R) -> Result<(), String> {
    loop {
        let available = input
            .fill_buf()
            .map_err(|error| format!("Failed to read stdin: {error}"))?;
        if available.is_empty() {
            return Ok(());
        }
        if let Some(index) = available.iter().position(|byte| *byte == b'\n') {
            input.consume(index + 1);
            return Ok(());
        }
        let length = available.len();
        input.consume(length);
    }
}

fn write_json<W: Write>(output: &mut W, value: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *output, value).map_err(write_failure)?;
    output.write_all(b"\n").map_err(write_failure)?;
    output.flush().map_err(write_failure)
}

fn write_failure(error: impl std::fmt::Display) -> String {
    format!("Failed to write stdout: {error}")
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use reqwest::Url;
    use serde_json::Value;

    use crate::config::Config;

    use super::{read_bounded_line_with_limit, LineRead, Server};

    fn test_server() -> Server {
        Server::new(Config {
            api_base: Url::parse("http://127.0.0.1:9/api/").unwrap(),
            auth_token: "test".to_string(),
            custom_headers: Vec::new(),
            timeout: Duration::from_millis(100),
            redact_env: false,
            redact_fields: Vec::new(),
            enabled_tags: None,
        })
        .unwrap()
    }

    #[test]
    fn discards_oversized_lines_without_retaining_their_buffer() {
        let mut input = Cursor::new(b"123456789\nok\r\n");
        let mut line = Vec::with_capacity(2);
        assert!(matches!(
            read_bounded_line_with_limit(&mut input, &mut line, 4).unwrap(),
            LineRead::TooLarge
        ));
        assert!(line.capacity() <= 4096);
        assert!(matches!(
            read_bounded_line_with_limit(&mut input, &mut line, 4).unwrap(),
            LineRead::Message
        ));
        assert_eq!(line, b"ok");
    }

    #[test]
    fn keeps_ping_responsive_and_suppresses_cancelled_call_results() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let upstream = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 4096];
            let _ = stream.read(&mut request).unwrap();
            thread::sleep(Duration::from_millis(100));
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                )
                .unwrap();
        });
        let mut server = Server::new(Config {
            api_base: Url::parse(&format!("http://{address}/api/")).unwrap(),
            auth_token: "test".to_string(),
            custom_headers: Vec::new(),
            timeout: Duration::from_secs(1),
            redact_env: false,
            redact_fields: Vec::new(),
            enabled_tags: None,
        })
        .unwrap();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"application-one\",\"arguments\":{\"applicationId\":\"app\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{\"requestId\":2,\"reason\":\"test\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n"
        );
        let mut output = Vec::new();
        server.run(Cursor::new(input), &mut output).unwrap();
        upstream.join().unwrap();

        let responses = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert!(responses.iter().any(|response| response["id"] == 1));
        assert!(responses.iter().any(|response| response["id"] == 3));
        assert!(!responses.iter().any(|response| response["id"] == 2));
    }

    #[test]
    fn handles_initialize_ping_and_notifications() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":\"init\",\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n"
        );
        let mut output = Vec::new();
        test_server()
            .run(Cursor::new(input.as_bytes()), &mut output)
            .unwrap();
        let lines = String::from_utf8(output).unwrap();
        let responses = lines
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], "init");
        assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(responses[1]["id"], 2);
    }

    #[test]
    fn matches_sdk_tool_errors_for_unknown_tools_and_omitted_arguments() {
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"test\",\"version\":\"1\"}}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"does-not-exist\",\"arguments\":{}}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{\"name\":\"project-all\"}}\n"
        );
        let mut output = Vec::new();
        test_server()
            .run(Cursor::new(input.as_bytes()), &mut output)
            .unwrap();
        let responses = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(responses[1]["result"]["isError"], true);
        assert_eq!(
            responses[1]["result"]["content"][0]["text"],
            "MCP error -32602: Tool does-not-exist not found"
        );
        assert_eq!(responses[2]["result"]["isError"], true);
        assert!(responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("expected object, received undefined"));
    }

    #[test]
    fn emits_standard_errors_and_never_replies_to_unknown_notifications() {
        let input = concat!(
            "not-json\n",
            "[]\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/unknown\"}\n"
        );
        let mut output = Vec::new();
        test_server()
            .run(Cursor::new(input.as_bytes()), &mut output)
            .unwrap();
        let responses = String::from_utf8(output).unwrap();
        let codes = responses
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap()["error"]["code"].clone())
            .collect::<Vec<_>>();
        assert_eq!(codes, vec![Value::from(-32700), Value::from(-32600)]);
    }
}
