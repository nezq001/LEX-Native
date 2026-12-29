use base64::{engine::general_purpose::STANDARD, Engine as _};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    body::{Bytes, Incoming},
    server::conn::http1,
    service::service_fn,
    Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    convert::Infallible,
    io::{self, BufRead, Read, Write},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use windows::{
    core::w,
    Win32::{
        Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, WAIT_OBJECT_0},
        Security::Cryptography::*,
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    },
};

use crate::profile;

const LIMIT: usize = 8192;
const HOOK_LIMIT: usize = 65536;

#[derive(Clone, Debug, Serialize)]
pub struct Row {
    pub agent: String,
    pub session: String,
    pub event: &'static str,
    pub state: &'static str,
    pub tool: String,
    pub timestamp: u64,
    #[serde(skip)]
    process: Option<Arc<ClientProcess>>,
}

impl Row {
    pub(crate) fn live(&self) -> bool {
        self.process.is_some()
    }
}

#[derive(Debug)]
struct ClientProcess(HANDLE);

impl Drop for ClientProcess {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Default)]
pub struct View(Arc<Mutex<Vec<Row>>>);

impl View {
    pub fn rows(&self) -> Vec<Row> {
        self.0
            .lock()
            .map(|mut rows| {
                for row in rows.iter_mut() {
                    if row.process.as_ref().is_some_and(|process| unsafe {
                        WaitForSingleObject(process.0, 0) == WAIT_OBJECT_0
                    }) {
                        row.event = "McpDisconnected";
                        row.state = "MCP отключён";
                        row.timestamp = profile::unix_seconds();
                        row.process = None;
                    }
                }
                rows.clone()
            })
            .unwrap_or_default()
    }

    fn accept(&self, mut row: Row) -> io::Result<()> {
        if row.event == "McpConnected" {
            let pid = row
                .session
                .strip_prefix("desktop-")
                .and_then(|pid| pid.parse::<u32>().ok());
            row.process = pid.and_then(|pid| unsafe {
                OpenProcess(PROCESS_SYNCHRONIZE, false, pid)
                    .ok()
                    .map(|handle| Arc::new(ClientProcess(handle)))
            });
        }
        let mut rows = self
            .0
            .lock()
            .map_err(|_| io::Error::other("agent status storage unavailable"))?;
        rows.retain(|old| old.agent != row.agent || old.session != row.session);
        rows.insert(0, row);
        rows.truncate(80);
        Ok(())
    }
}

pub fn agent_name(key: &str) -> &str {
    match key {
        "claude" => "Claude Code",
        "claude-desktop" => "Claude Desktop",
        "codex" => "Codex",
        "cursor" => "Cursor",
        "gemini" => "Gemini CLI",
        "antigravity" => "Antigravity",
        "copilot" => "Copilot CLI",
        "opencode" => "OpenCode",
        "muse" => "Muse Code",
        "amp" => "Amp",
        "hermes" => "Hermes",
        _ => key,
    }
}

fn slug(value: &str, max: usize, extra: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

fn parse(value: &Value) -> io::Result<Row> {
    if !value.is_object() {
        return Err(io::Error::other("expected event object"));
    }
    let agent = value["lex_agent"]
        .as_str()
        .unwrap_or("other")
        .to_ascii_lowercase();
    let cursor_conversation = if agent == "cursor" {
        value["conversation_id"]
            .as_str()
            .filter(|id| !id.is_empty())
    } else {
        None
    };
    let session = cursor_conversation.or_else(|| {
        [
            "session_id",
            "sessionId",
            "conversation_id",
            "conversationId",
            "thread-id",
            "thread_id",
        ]
        .into_iter()
        .find_map(|key| value[key].as_str().filter(|id| !id.is_empty()))
    });
    if !slug(&agent, 24, b"-") || session.is_some_and(|id| !slug(id, 128, b"_.:/-")) {
        return Err(io::Error::other("invalid agent or session identifier"));
    }
    let raw = ["hook_event_name", "event", "type"]
        .into_iter()
        .find_map(|key| value[key].as_str())
        .unwrap_or("");
    let normalized: String = raw
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase() as char)
        .collect();
    let (event, state) = match normalized.as_str() {
        "sessionstart" | "sessioncreated" => ("SessionStart", "Ожидает"),
        "workspaceopen" if agent == "cursor" => ("WorkspaceOpen", "Редактор открыт"),
        "userpromptsubmit"
        | "userpromptsubmitted"
        | "userprompttransformed"
        | "beforeagent"
        | "beforesubmitprompt"
        | "agentstart"
        | "preinvocation"
        | "beforeinvocation" => ("UserPromptSubmit", "Думает"),
        "pretooluse" | "beforetool" | "toolcall" => ("PreToolUse", "Выполняет"),
        "posttooluse" | "aftertool" | "toolresult" | "afterfileedit" | "aftershellexecution" => {
            ("PostToolUse", "Выполняет")
        }
        "posttoolusefailure" | "toolerror" => ("PostToolUseFailure", "Ошибка инструмента"),
        "stop" | "afteragent" | "agentstop" | "agentend" | "sessionidle" | "agentturncomplete"
        | "postinvocation" => ("Stop", "Готово"),
        "stopfailure" | "sessionerror" | "erroroccurred" => ("StopFailure", "Ошибка"),
        "interrupt" => ("Interrupt", "Прервана"),
        "mcpconnected" if agent == "claude-desktop" => ("McpConnected", "MCP подключён"),
        "mcpdisconnected" if agent == "claude-desktop" => ("McpDisconnected", "MCP отключён"),
        "backgroundtasks" if agent == "antigravity" => ("BackgroundTasks", "Фоновые задачи"),
        "sessionend" | "sessiondeleted" => ("SessionEnd", "Завершена"),
        "permissionrequest" => ("PermissionRequest", "Подтверждение в клиенте"),
        "subagentstart" => ("SubagentStart", "Подзадача"),
        "subagentstop" => ("SubagentStop", "Подзадача завершена"),
        _ => ("Notification", "Уведомление"),
    };
    let tool = value["tool_name"]
        .as_str()
        .or_else(|| value["toolCall"]["name"].as_str())
        .filter(|text| slug(text, 64, b"_.:-") && !text.to_ascii_lowercase().starts_with("sk-"))
        .unwrap_or("");
    Ok(Row {
        agent,
        session: session
            .unwrap_or(if event == "WorkspaceOpen" {
                "workspace"
            } else {
                "default"
            })
            .into(),
        event,
        state,
        tool: tool.into(),
        timestamp: profile::unix_seconds(),
        process: None,
    })
}

fn metadata(value: &Value, agent: Option<&str>, event: Option<&str>) -> Value {
    let mut fields = serde_json::Map::new();
    for key in [
        "lex_agent",
        "hook_event_name",
        "event",
        "type",
        "session_id",
        "sessionId",
        "conversation_id",
        "conversationId",
        "thread-id",
        "thread_id",
        "tool_name",
    ] {
        if let Some(value) = value[key].as_str() {
            fields.insert(key.into(), value.into());
        }
    }
    if !fields.contains_key("tool_name") {
        if let Some(name) = value["toolName"]
            .as_str()
            .or_else(|| value["toolCall"]["name"].as_str())
        {
            fields.insert("tool_name".into(), name.into());
        }
    }
    if let Some(agent) = agent {
        fields.insert("lex_agent".into(), agent.into());
        if agent == "cursor" && matches!(event, Some("stop" | "sessionEnd")) {
            let status = if event == Some("stop") {
                "status"
            } else {
                "reason"
            };
            let end = match value[status].as_str() {
                Some("error") => Some("StopFailure"),
                Some("aborted") => Some("Interrupt"),
                _ => None,
            };
            if let Some(end) = end {
                fields.insert("hook_event_name".into(), end.into());
            }
        }
        if agent == "copilot" && event == Some("sessionEnd") {
            match value["reason"].as_str() {
                Some("abort") => {
                    fields.insert("hook_event_name".into(), "Interrupt".into());
                }
                Some("error" | "timeout") => {
                    fields.insert("hook_event_name".into(), "StopFailure".into());
                }
                _ => {}
            }
        }
        if agent == "copilot"
            && event == Some("sessionStart")
            && value["initialPrompt"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty())
        {
            fields.insert("hook_event_name".into(), "UserPromptSubmit".into());
        }
        if agent == "antigravity" && event == Some("Stop") {
            let stop = match value["terminationReason"].as_str() {
                Some("error" | "max_steps_exceeded") => Some("StopFailure"),
                Some("cancelled" | "canceled" | "aborted" | "user_cancelled" | "user_cancel") => {
                    Some("Interrupt")
                }
                _ if value["fullyIdle"] == false => Some("BackgroundTasks"),
                _ => None,
            };
            if let Some(stop) = stop {
                fields.insert("hook_event_name".into(), stop.into());
            }
        }
    }
    if !fields.contains_key("hook_event_name") {
        if let Some(event) = event {
            fields.insert("hook_event_name".into(), event.into());
        }
    }
    Value::Object(fields)
}

#[derive(Serialize, Deserialize)]
struct Bridge {
    port: u16,
    token_dpapi: String,
}

pub(crate) fn crypt(bytes: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB::default();
    // DPAPI allocates the output with LocalAlloc; the input is borrowed for this call only.
    unsafe {
        if protect {
            CryptProtectData(
                &input,
                w!("LEX Native agent bridge"),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
        .map_err(io::Error::other)?;
        let result = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(HLOCAL(out.pbData.cast()));
        Ok(result)
    }
}

pub struct Server {
    task: JoinHandle<()>,
    path: PathBuf,
}

impl Server {
    pub async fn start(root: &Path, view: View) -> io::Result<Self> {
        let mut token = [0u8; 32];
        let status = unsafe { BCryptGenRandom(None, &mut token, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
        if status.is_err() {
            return Err(io::Error::other("agent bridge RNG unavailable"));
        }
        let secret = STANDARD.encode(token);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let bridge = Bridge {
            port: listener.local_addr()?.port(),
            token_dpapi: STANDARD.encode(crypt(secret.as_bytes(), true)?),
        };
        let path = root.join("agent-bridge.json");
        profile::write(&path, &bridge)?;
        let authorized = Arc::new(format!("Bearer {secret}"));
        let task = tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    _ = clients.join_next(), if !clients.is_empty() => {}
                    connected = listener.accept() => {
                        let Ok((stream, _)) = connected else { break; };
                        if clients.len() >= 16 { continue; }
                        let auth = authorized.clone();
                        let view = view.clone();
                        clients.spawn(async move {
                            let service = service_fn(move |request| receive(request, view.clone(), auth.clone()));
                            let _ = timeout(Duration::from_secs(3),
                                http1::Builder::new().keep_alive(false).serve_connection(TokioIo::new(stream), service)).await;
                        });
                    }
                }
            }
        });
        Ok(Self { task, path })
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
        let _ = std::fs::remove_file(&self.path);
    }
}

fn same(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0, |diff, (a, b)| diff | (a ^ b))
            == 0
}

async fn receive(
    request: Request<Incoming>,
    view: View,
    token: Arc<String>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let headers = request.headers();
    let valid = headers
        .get("authorization")
        .is_some_and(|value| same(value.as_bytes(), token.as_bytes()))
        && !headers.contains_key("origin");
    if !valid {
        return Ok(response(
            StatusCode::FORBIDDEN,
            json!({"error":"forbidden"}),
        ));
    }
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if path == "/sessions" && method == hyper::Method::GET {
        return Ok(response(StatusCode::OK, json!({"sessions":view.rows()})));
    }
    if path != "/events" || method != hyper::Method::POST {
        return Ok(response(
            StatusCode::NOT_FOUND,
            json!({"error":"unknown route"}),
        ));
    }
    let result = async {
        let data = Limited::new(request.into_body(), LIMIT)
            .collect()
            .await
            .map_err(io::Error::other)?
            .to_bytes();
        let value = serde_json::from_slice(&data).map_err(io::Error::other)?;
        let row = parse(&value)?;
        view.accept(row)?;
        Ok::<_, io::Error>(())
    }
    .await;
    Ok(if result.is_ok() {
        response(StatusCode::OK, json!({"ok":true}))
    } else {
        response(StatusCode::BAD_REQUEST, json!({"error":"invalid event"}))
    })
}

fn response(status: StatusCode, value: Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(value.to_string())))
        .expect("static response")
}

async fn call(root: &Path, data: Option<Value>) -> Result<Value, Box<dyn std::error::Error>> {
    let file = std::fs::read(root.join("agent-bridge.json"))?;
    if file.len() > 4096 {
        return Err(io::Error::other("invalid bridge").into());
    }
    let bridge: Bridge = serde_json::from_slice(&file)?;
    let token = String::from_utf8(crypt(&STANDARD.decode(bridge.token_dpapi)?, false)?)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(
        TcpStream::connect((Ipv4Addr::LOCALHOST, bridge.port)).await?,
    ))
    .await?;
    let task = tokio::spawn(connection);
    let request = Request::builder()
        .method(if data.is_some() { "POST" } else { "GET" })
        .uri(if data.is_some() {
            "/events"
        } else {
            "/sessions"
        })
        .header("host", format!("127.0.0.1:{}", bridge.port))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(
            data.map(|v| v.to_string()).unwrap_or_default(),
        )))?;
    let reply = sender.send_request(request).await?;
    if !reply.status().is_success() {
        task.abort();
        return Err(io::Error::other("agent bridge rejected request").into());
    }
    let data = Limited::new(reply.into_body(), 128 * 1024)
        .collect()
        .await
        .map_err(io::Error::other)?
        .to_bytes();
    task.abort();
    Ok(serde_json::from_slice(&data)?)
}

pub async fn sessions(root: &Path) -> Result<Value, Box<dyn std::error::Error>> {
    timeout(Duration::from_secs(2), call(root, None)).await?
}

pub async fn hook(root: &Path, agent: &str, event: &str) {
    let mut input = String::new();
    if io::stdin()
        .take(HOOK_LIMIT as u64 + 1)
        .read_to_string(&mut input)
        .is_err()
        || input.len() > HOOK_LIMIT
    {
        return;
    }
    let value = if input.trim().is_empty() {
        json!({})
    } else {
        let Ok(value) = serde_json::from_str::<Value>(&input) else {
            return;
        };
        value
    };
    let data = metadata(&value, Some(agent), Some(event));
    if agent == "antigravity" && data["conversationId"].as_str().is_none_or(str::is_empty) {
        return;
    }
    if matches!(agent, "copilot" | "opencode")
        && !["sessionId", "session_id"]
            .iter()
            .any(|key| data[*key].as_str().is_some_and(|id| !id.is_empty()))
    {
        return;
    }
    let _ = timeout(Duration::from_secs(2), call(root, Some(data))).await;
}

async fn desktop_mcp_state(root: &Path, session: &str, event: &str) -> bool {
    matches!(timeout(
        Duration::from_millis(800),
        call(root, Some(json!({"lex_agent":"claude-desktop","session_id":session,"hook_event_name":event}))),
    ).await, Ok(Ok(_)))
}

async fn refresh_desktop_mcp(root: &Path, session: &str, method: &str, connected: bool) -> bool {
    if matches!(method, "notifications/initialized" | "tools/list" | "ping") {
        // The desktop may have restarted since the previous MCP probe.
        desktop_mcp_state(root, session, "McpConnected").await || connected
    } else {
        connected
    }
}

pub async fn mcp(root: &Path, claude_desktop: bool) -> io::Result<()> {
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let session = format!("desktop-{}", std::process::id());
    let mut connected = false;
    loop {
        let mut line = Vec::new();
        if (&mut input)
            .take(HOOK_LIMIT as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            break;
        }
        if line.len() > HOOK_LIMIT {
            if !line.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            continue;
        }
        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        let method = message["method"].as_str().unwrap_or("");
        if claude_desktop {
            connected = refresh_desktop_mcp(root, &session, method, connected).await;
        }
        let Some(id) = message.get("id") else {
            continue;
        };
        let result = match method {
            "initialize" => {
                let offered = message["params"]["protocolVersion"].as_str().unwrap_or("");
                let version = match offered {
                    "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => offered,
                    _ => "2025-11-25",
                };
                json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"lex-native","version":crate::VERSION}})
            }
            "ping" => json!({}),
            "tools/list" if claude_desktop => json!({"tools":[{
                "name":"lex_connection_status",
                "description":"Check the local connection to LEX Native.",
                "inputSchema":{"type":"object","properties":{}},
                "annotations":{"readOnlyHint":true,"openWorldHint":false}
            }]}),
            "tools/list" => json!({"tools":[
                {"name":"lex_sessions","description":"Read local agent status","inputSchema":{"type":"object","properties":{}}},
                {"name":"lex_notify","description":"Report local session metadata without executing tools","inputSchema":{"type":"object","properties":{"lex_agent":{"type":"string"},"session_id":{"type":"string"},"hook_event_name":{"type":"string"},"tool_name":{"type":"string"}},"required":["lex_agent","session_id","hook_event_name"]}}
            ]}),
            "tools/call" if claude_desktop => {
                if message["params"]["name"] == "lex_connection_status" {
                    connected = desktop_mcp_state(root, &session, "McpConnected").await;
                    let text = if connected {
                        "LEX Native is connected."
                    } else {
                        "LEX Native is unavailable."
                    };
                    json!({"content":[{"type":"text","text":text}],"isError":!connected})
                } else {
                    json!({"content":[{"type":"text","text":"Unknown tool"}],"isError":true})
                }
            }
            "tools/call" => {
                let args = &message["params"]["arguments"];
                let result = match message["params"]["name"].as_str() {
                    Some("lex_sessions") => sessions(root).await,
                    Some("lex_notify") => timeout(
                        Duration::from_secs(2),
                        call(root, Some(metadata(args, None, None))),
                    )
                    .await
                    .unwrap_or_else(|e| Err(e.into())),
                    _ => Err(io::Error::other("unknown tool").into()),
                };
                match result {
                    Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}]}),
                    Err(_) => {
                        json!({"isError":true,"content":[{"type":"text","text":"LEX Native agent bridge unavailable or request rejected"}]})
                    }
                }
            }
            _ => {
                writeln!(
                    output,
                    "{}",
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})
                )?;
                output.flush()?;
                continue;
            }
        };
        writeln!(
            output,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"result":result})
        )?;
        output.flush()?;
    }
    if connected {
        desktop_mcp_state(root, &session, "McpDisconnected").await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_profile::TestProfile;

    #[tokio::test]
    async fn desktop_mcp_probe_reregisters_after_bridge_restart() {
        let profile = TestProfile::new();
        let root = profile.path();
        let session = format!("desktop-{}", std::process::id());
        let first_view = View::default();
        let first_server = Server::start(root, first_view.clone()).await.unwrap();
        let connected =
            refresh_desktop_mcp(root, &session, "notifications/initialized", false).await;
        assert!(connected);
        assert_eq!(first_view.rows()[0].session, session);
        drop(first_server);

        let new_view = View::default();
        let _new_server = Server::start(root, new_view.clone()).await.unwrap();
        assert!(new_view.rows().is_empty());
        let connected = refresh_desktop_mcp(root, &session, "ping", connected).await;
        assert!(connected);
        assert!(refresh_desktop_mcp(root, &session, "tools/list", connected).await);
        let rows = new_view.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session, session);
        assert_eq!(rows[0].event, "McpConnected");
    }

    #[test]
    fn canonical_events_and_metadata() {
        let input = json!({"event":"BeforeTool","conversationId":"fixture","summary":"private",
            "prompt":"private","toolCall":{"name":"Read","arguments":{"path":"private"}}});
        let clean = metadata(&input, Some("gemini"), None);
        assert!(!clean.to_string().contains("private"));
        let row = parse(&clean).unwrap();
        assert_eq!((row.event, row.tool.as_str()), ("PreToolUse", "Read"));
        assert!(parse(&json!({"lex_agent":"bad\n"})).is_err());
    }
}
