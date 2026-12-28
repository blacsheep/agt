//! A loopback MCP endpoint (Streamable HTTP, JSON responses) that offers agt's
//! framework tools to an engine for the length of one turn.
//!
//! Only `127.0.0.1` is bound, and every request must carry a random bearer
//! token. Tool calls are not run on the server thread: they are handed to the
//! engine's own thread, which runs them through the same callback, and so
//! inside the same scheduler fence, as any other tool call.
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock, mpsc::RecvTimeoutError};
use std::time::Duration;

const MAX_BODY: usize = 4 * 1024 * 1024;
pub const STDIO_BRIDGE_TOKEN_ENV: &str = "AGT_MCP_BRIDGE_TOKEN";

#[derive(Clone, Debug)]
struct BridgeLauncher {
    executable: PathBuf,
    prefix_args: Vec<String>,
}

fn launcher_slot() -> &'static Mutex<Option<BridgeLauncher>> {
    static SLOT: OnceLock<Mutex<Option<BridgeLauncher>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// Register the command (`agt` or `agt-studio --agt-cli`) used to spawn the
/// stdio-to-HTTP MCP bridge for ACP engines that do not accept HTTP MCP servers.
pub fn register_stdio_bridge(executable: PathBuf, prefix_args: Vec<String>) {
    let mut slot = launcher_slot().lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(BridgeLauncher {
        executable,
        prefix_args,
    });
}

pub(crate) fn stdio_bridge_available() -> bool {
    launcher_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

pub(crate) fn stdio_server(bridge: &Bridge) -> Option<Value> {
    let launcher = launcher_slot()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    let mut args = launcher.prefix_args;
    args.extend([
        "harness".into(),
        "mcp-bridge".into(),
        "--url".into(),
        bridge.url.clone(),
    ]);
    Some(json!({
        "name": "agt",
        "command": launcher.executable.to_string_lossy(),
        "args": args,
        "env": [{"name": STDIO_BRIDGE_TOKEN_ENV, "value": bridge.token}],
    }))
}

/// A tool call waiting for the engine thread, and where to send its result.
pub(crate) struct Call {
    pub name: String,
    pub arguments: Value,
    pub reply: Sender<Value>,
}

/// A native tool approval request waiting for the engine thread (used by Pi).
pub(crate) struct ApprovalCall {
    pub tool_name: String,
    pub input: Value,
    pub reply: Sender<Value>,
}

pub(crate) struct Bridge {
    pub url: String,
    pub token: String,
    pub calls: Receiver<Call>,
    pub approvals: Receiver<ApprovalCall>,
    stop: Arc<AtomicBool>,
}

impl Bridge {
    /// Start serving `tools` (MCP tool descriptors) until the bridge is dropped.
    pub(crate) fn start(tools: Vec<Value>, timeout: Duration) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("cannot open the tool bridge")?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let token = uuid::Uuid::new_v4().simple().to_string();
        let (sender, calls) = mpsc::channel();
        let (approval_sender, approvals) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Server {
            tools,
            token: token.clone(),
            sender,
            approval_sender,
            timeout,
        });
        let stopped = stop.clone();
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let state = state.clone();
                        std::thread::spawn(move || {
                            let _ = state.serve(stream);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            url,
            token,
            calls,
            approvals,
            stop,
        })
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Server {
    tools: Vec<Value>,
    token: String,
    sender: Sender<Call>,
    approval_sender: Sender<ApprovalCall>,
    timeout: Duration,
}

impl Server {
    fn serve(&self, stream: TcpStream) -> Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut writer = stream;
        // Keep-alive: one connection may carry several requests.
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or("").to_owned();
            let path = parts.next().unwrap_or("/mcp").to_owned();
            let mut length = 0;
            let mut authorized = false;
            let mut close = false;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header)?;
                let header = header.trim_end();
                if header.is_empty() {
                    break;
                }
                if let Some((name, value)) = header.split_once(':') {
                    let value = value.trim();
                    match name.trim().to_ascii_lowercase().as_str() {
                        "content-length" => length = value.parse().unwrap_or(0),
                        "authorization" => {
                            authorized = value == format!("Bearer {}", self.token);
                        }
                        "connection" => close = value.eq_ignore_ascii_case("close"),
                        _ => {}
                    }
                }
            }
            if length > MAX_BODY {
                return respond(&mut writer, 413, None);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body)?;
            if !authorized {
                respond(&mut writer, 401, None)?;
                if close {
                    let _ = writer.shutdown(std::net::Shutdown::Write);
                    return Ok(());
                }
                continue;
            }
            match (method.as_str(), path.as_str()) {
                ("POST", "/approval") => {
                    let message: Value = match serde_json::from_slice(&body) {
                        Ok(message) => message,
                        Err(_) => {
                            respond(&mut writer, 400, None)?;
                            continue;
                        }
                    };
                    let reply = self.handle_approval(&message);
                    respond(&mut writer, 200, Some(&reply))?;
                }
                ("POST", _) => {
                    let message: Value = match serde_json::from_slice(&body) {
                        Ok(message) => message,
                        Err(_) => {
                            respond(&mut writer, 400, None)?;
                            continue;
                        }
                    };
                    match self.handle(&message) {
                        Some(reply) => respond(&mut writer, 200, Some(&reply))?,
                        None => respond(&mut writer, 202, None)?,
                    }
                }
                // No server-initiated stream; sessions need no explicit end.
                ("DELETE", _) => respond(&mut writer, 200, None)?,
                _ => respond(&mut writer, 405, None)?,
            }
            if close {
                let _ = writer.shutdown(std::net::Shutdown::Write);
                return Ok(());
            }
        }
    }

    /// The JSON-RPC reply, or `None` for a notification.
    fn handle(&self, message: &Value) -> Option<Value> {
        let id = message.get("id")?.clone();
        let result = match message["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": message["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "agt", "version": env!("CARGO_PKG_VERSION")},
            }),
            Some("ping") => json!({}),
            Some("tools/list") => json!({"tools": self.tools}),
            Some("tools/call") => {
                let (reply, result) = mpsc::channel();
                let call = Call {
                    name: message["params"]["name"].as_str().unwrap_or("").to_owned(),
                    arguments: message["params"]["arguments"].clone(),
                    reply,
                };
                if self.sender.send(call).is_err() {
                    return Some(error(id, "the turn has ended"));
                }
                match result.recv_timeout(self.timeout) {
                    Ok(value) => value,
                    Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                        return Some(error(id, "the turn has ended"));
                    }
                }
            }
            _ => {
                return Some(json!({"jsonrpc":"2.0","id":id,
                    "error":{"code":-32601,"message":"method not found"}}));
            }
        };
        Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }

    fn handle_approval(&self, message: &Value) -> Value {
        let (reply, result) = mpsc::channel();
        let call = ApprovalCall {
            tool_name: message["toolName"].as_str().unwrap_or("unknown").to_owned(),
            input: message["input"].clone(),
            reply,
        };
        if self.approval_sender.send(call).is_err() {
            return json!({"decision":"cancel","reason":"the turn has ended"});
        }
        match result.recv_timeout(self.timeout) {
            Ok(value) => value,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                json!({"decision":"cancel","reason":"the turn has ended"})
            }
        }
    }
}

fn parse_loopback_url(url: &str) -> Result<(String, String)> {
    let rest = url
        .strip_prefix("http://127.0.0.1:")
        .context("mcp-bridge URL must target http://127.0.0.1:<port>")?;
    let (port, path) = match rest.split_once('/') {
        Some((port, path)) => (port, format!("/{path}")),
        None => (rest, "/mcp".into()),
    };
    let port: u16 = port.parse().context("invalid loopback port")?;
    Ok((format!("127.0.0.1:{port}"), path))
}

/// Forward newline-delimited MCP JSON-RPC from stdin/stdout to an active loopback `Bridge`.
pub fn run_stdio_bridge(url: &str, token: &str) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    run_stdio_bridge_io(url, token, stdin.lock(), stdout.lock())
}

fn run_stdio_bridge_io<R: BufRead, W: Write>(
    url: &str,
    token: &str,
    mut reader: R,
    mut writer: W,
) -> Result<()> {
    let (addr, path) = parse_loopback_url(url)?;
    loop {
        let mut line = Vec::new();
        let n = reader
            .by_ref()
            .take(MAX_BODY as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        if line.len() > MAX_BODY {
            bail!("MCP frame exceeds 4 MiB");
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let body: Value = serde_json::from_slice(&line).context("invalid MCP JSON-RPC frame")?;
        let payload = body.to_string();
        let mut stream = TcpStream::connect(&addr).context("cannot connect to agt MCP bridge")?;
        write!(
            stream,
            "POST {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        )?;
        stream.flush()?;
        let mut response = BufReader::new(stream);
        let mut status_line = String::new();
        if response.read_line(&mut status_line)? == 0 {
            bail!("agt MCP bridge closed the connection");
        }
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .context("invalid HTTP status from agt MCP bridge")?;
        let mut content_length = 0usize;
        loop {
            let mut header = String::new();
            response.read_line(&mut header)?;
            let trimmed = header.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        if content_length > MAX_BODY {
            bail!("agt MCP bridge response exceeds 4 MiB");
        }
        let mut response_body = vec![0u8; content_length];
        if content_length > 0 {
            response.read_exact(&mut response_body)?;
        }
        if status == 200 && !response_body.is_empty() {
            writer.write_all(&response_body)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        } else if status != 202 {
            bail!("agt MCP bridge rejected request with HTTP {status}");
        }
    }
}

fn error(id: Value, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":message}})
}

fn respond(writer: &mut TcpStream, status: u16, body: Option<&Value>) -> Result<()> {
    let text = body.map(Value::to_string).unwrap_or_default();
    let reason = match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        405 => "Method Not Allowed",
        _ => "Payload Too Large",
    };
    write!(
        writer,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}",
        text.len()
    )?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn post(url: &str, token: &str, body: Value) -> (u16, String) {
        let address = url.trim_start_matches("http://").split('/').next().unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        let text = body.to_string();
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        )
        .unwrap();
        stream.flush().unwrap();
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).unwrap();
        let status = status_line[9..12].parse().unwrap();
        let mut content_length = 0usize;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            let trimmed = header.trim_end();
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body_bytes = vec![0u8; content_length];
        if content_length > 0 {
            reader.read_exact(&mut body_bytes).unwrap();
        }
        (status, String::from_utf8(body_bytes).unwrap())
    }

    #[test]
    fn tools_run_on_the_engine_thread_and_strangers_are_refused() {
        let bridge = Bridge::start(
            vec![json!({"name":"echo","inputSchema":{"type":"object"}})],
            Duration::from_secs(5),
        )
        .unwrap();
        let (url, token) = (bridge.url.clone(), bridge.token.clone());
        assert_eq!(
            post(
                &url,
                "wrong",
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})
            )
            .0,
            401
        );
        let (status, body) = post(
            &url,
            &token,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        );
        assert_eq!(status, 200);
        assert!(body.contains("\"echo\""));
        assert_eq!(
            post(
                &url,
                &token,
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .0,
            202
        );
        let caller = std::thread::spawn(move || {
            post(
                &url,
                &token,
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"x":1}}}),
            )
        });
        let call = bridge.calls.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(call.name, "echo");
        assert_eq!(call.arguments["x"], 1);
        call.reply
            .send(json!({"content":[{"type":"text","text":"done"}]}))
            .unwrap();
        let (status, body) = caller.join().unwrap();
        assert_eq!(status, 200);
        assert!(body.contains("done"));
    }

    #[test]
    fn stdio_bridge_forwards_mcp_jsonrpc_and_rejects_remote_urls() {
        assert!(parse_loopback_url("https://example.com/mcp").is_err());
        let bridge = Bridge::start(
            vec![json!({"name":"echo","inputSchema":{"type":"object"}})],
            Duration::from_secs(5),
        )
        .unwrap();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n"
        );
        let mut output = Vec::new();
        run_stdio_bridge_io(&bridge.url, &bridge.token, input.as_bytes(), &mut output).unwrap();
        let lines: Vec<Value> = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["id"], 1);
        assert_eq!(lines[0]["result"]["serverInfo"]["name"], "agt");
        assert_eq!(lines[1]["id"], 2);
        assert_eq!(lines[1]["result"]["tools"][0]["name"], "echo");
    }

    #[test]
    fn approvals_route_through_loopback_bridge() {
        let bridge = Bridge::start(Vec::new(), Duration::from_secs(5)).unwrap();
        let (url, token) = (bridge.url.clone(), bridge.token.clone());
        let addr = url
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap()
            .to_owned();
        let caller = std::thread::spawn(move || {
            let mut stream = TcpStream::connect(&addr).unwrap();
            let text = json!({"toolName":"bash","input":{"command":"ls"}}).to_string();
            write!(
                stream,
                "POST /approval HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            )
            .unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            resp
        });
        let req = bridge
            .approvals
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert_eq!(req.tool_name, "bash");
        assert_eq!(req.input["command"], "ls");
        req.reply.send(json!({"decision":"accept"})).unwrap();
        let resp = caller.join().unwrap();
        assert!(resp.contains("200 OK") && resp.contains("\"accept\""));
    }
}
