//! End-to-end integration test for cross-platform remote node control:
//! - Issuing a `DeviceKind::Node` token
//! - Enforcing that node tokens are rejected on normal routes (`403`) and accepted on `/v1/node/*`
//! - Connecting a remote node over SSE (`GET /v1/node/stream`)
//! - Listing online nodes (`GET /v1/nodes`)
//! - Executing remote commands & file operations (`exec`, `write`, `read`, `edit`, `list`, `search`)
//! - Revoking the node device and verifying it disconnects cleanly.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crossagents_api_types::{
    Agent, CreateAgentRequest, CreateDeviceRequest, CreateDeviceResponse, DeviceKind,
    ListNodesResponse, ListPluginsResponse, NodeEditFileRequest, NodeEditFileResponse,
    NodeExecRequest, NodeExecResponse, NodeListFilesRequest, NodeListFilesResponse,
    NodeReadFileRequest, NodeReadFileResponse, NodeRpcCall, NodeRpcOp, NodeRpcReply,
    NodeSearchFilesRequest, NodeSearchFilesResponse, NodeWriteFileRequest, NodeWriteFileResponse,
    SendMessageRequest, Transcript,
};
use crossagents_core::{
    Capabilities, CoreError, Driver, DriverKind, DriverSession, OutputStream, Prompt,
    SessionEvent, SessionEventKind, SessionSpec, StopReason, TurnOutcome,
};
use crossagents_hub::{HubConfig, Paths};
use crossagents_node::{
    DriverSource, NodeService, PluginSnapshot, RegisterInfo, Transport, TransportError,
    TransportServer,
};
use futures::StreamExt;
use serde_json::json;
use tokio::sync::{Mutex, mpsc, watch};

#[tokio::test]
async fn remote_node_channel_exec_and_file_ops_end_to_end() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let cfg = HubConfig::new(Paths::new(home.path().to_path_buf()), 0);
    let hub = crossagents_hub::start(cfg).await.unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Issue a node device credential.
    let created: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "linux-bot".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let node_token = created.token;
    let device_id = created.device.id;

    // 2. Node token must still be refused (403) on ordinary API routes.
    let denied = http
        .get(format!("{base}/v1/agents"))
        .bearer_auth(&node_token)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status().as_u16(), 403);

    // 3. Connect a simulated remote node over SSE (`/v1/node/stream`).
    let node_cwd = work.path().to_path_buf();
    let stream_url = format!(
        "{base}/v1/node/stream?os=linux&arch=x86_64&hostname=bot-vps&shell=bash&version=0.3.0"
    );
    let resp = http
        .get(stream_url)
        .bearer_auth(&node_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let node_task = {
        let http = http.clone();
        let base = base.clone();
        let token = node_token.clone();
        let cwd = node_cwd.clone();
        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut event = String::new();
            while let Some(Ok(bytes)) = stream.next().await {
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_owned();
                    buf.drain(..=pos);
                    if line.is_empty() {
                        event.clear();
                        continue;
                    }
                    if let Some(ev) = line.strip_prefix("event:") {
                        event = ev.trim().to_owned();
                        continue;
                    }
                    if let Some(data) = line.strip_prefix("data:")
                        && event == "call"
                    {
                        let call: NodeRpcCall = serde_json::from_str(data.trim()).unwrap();
                        let reply = handle_mock_node_op(&cwd, call.op);
                        let _ = http
                            .post(format!("{base}/v1/node/results/{}", call.call_id))
                            .bearer_auth(&token)
                            .json(&reply)
                            .send()
                            .await;
                    }
                }
            }
        })
    };

    // Wait briefly for the node registration to appear in `GET /v1/nodes`.
    let mut found = false;
    for _ in 0..30 {
        let list: ListNodesResponse = http
            .get(format!("{base}/v1/nodes"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list.nodes.iter().any(|n| n.name == "linux-bot" && !n.local) {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(found, "remote node did not register in GET /v1/nodes");

    // 4. Write -> Read -> Edit -> List -> Search -> Exec on remote node.
    let written: NodeWriteFileResponse = http
        .post(format!("{base}/v1/nodes/linux-bot/files/write"))
        .bearer_auth(&hub.token)
        .json(&NodeWriteFileRequest {
            path: "src/bot.py".into(),
            content: "print('hello old')\n".into(),
            create_dirs: Some(true),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(written.bytes, 19);

    let edited: NodeEditFileResponse = http
        .post(format!("{base}/v1/nodes/linux-bot/files/edit"))
        .bearer_auth(&hub.token)
        .json(&NodeEditFileRequest {
            path: "src/bot.py".into(),
            target: "hello old".into(),
            replacement: "hello v0.3.0".into(),
            replace_all: Some(false),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(edited.replacements, 1);

    let read: NodeReadFileResponse = http
        .post(format!("{base}/v1/nodes/linux-bot/files/read"))
        .bearer_auth(&hub.token)
        .json(&NodeReadFileRequest {
            path: "src/bot.py".into(),
            start_line: Some(1),
            end_line: Some(5),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read.content, "print('hello v0.3.0')");

    let listed: NodeListFilesResponse = http
        .post(format!("{base}/v1/nodes/linux-bot/files/list"))
        .bearer_auth(&hub.token)
        .json(&NodeListFilesRequest {
            path: "src".into(),
            max_entries: Some(50),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.entries.len(), 1);
    assert_eq!(listed.entries[0].name, "bot.py");

    let searched: NodeSearchFilesResponse = http
        .post(format!("{base}/v1/nodes/linux-bot/files/search"))
        .bearer_auth(&hub.token)
        .json(&NodeSearchFilesRequest {
            path: "".into(),
            pattern: "v0.3.0".into(),
            max_matches: Some(20),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(searched.matches.len(), 1);
    assert_eq!(searched.matches[0].line, 1);

    let exec: NodeExecResponse = http
        .post(format!("{base}/v1/nodes/linux-bot/exec"))
        .bearer_auth(&hub.token)
        .json(&NodeExecRequest {
            command: "echo ok".into(),
            cwd: None,
            timeout_secs: Some(10),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(exec.exit_code, Some(0));
    assert!(exec.stdout.contains("ok"));

    // 5. Revoking the device drops the remote node connection.
    http.delete(format!("{base}/v1/devices/{device_id}"))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), node_task).await;

    hub.shutdown();
    let _ = hub.wait().await;
}

fn handle_mock_node_op(root: &std::path::Path, op: NodeRpcOp) -> NodeRpcReply {
    match op {
        NodeRpcOp::WriteFile(req) => {
            let p = root.join(&req.path);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, req.content.as_bytes()).unwrap();
            NodeRpcReply {
                ok: true,
                payload: Some(json!({
                    "path": p.to_string_lossy(),
                    "bytes": req.content.len() as u64
                })),
                error: None,
            }
        }
        NodeRpcOp::EditFile(req) => {
            let p = root.join(&req.path);
            let text = std::fs::read_to_string(&p).unwrap();
            let next = text.replacen(&req.target, &req.replacement, 1);
            std::fs::write(&p, next.as_bytes()).unwrap();
            NodeRpcReply {
                ok: true,
                payload: Some(json!({
                    "path": p.to_string_lossy(),
                    "replacements": 1
                })),
                error: None,
            }
        }
        NodeRpcOp::ReadFile(req) => {
            let p = root.join(&req.path);
            let text = std::fs::read_to_string(&p).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            NodeRpcReply {
                ok: true,
                payload: Some(json!({
                    "path": p.to_string_lossy(),
                    "content": lines.join("\n"),
                    "total_lines": lines.len(),
                    "truncated": false
                })),
                error: None,
            }
        }
        NodeRpcOp::ListFiles(req) => {
            let p = root.join(&req.path);
            let mut entries = Vec::new();
            for e in std::fs::read_dir(&p).unwrap() {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                entries.push(json!({
                    "name": e.file_name().to_string_lossy(),
                    "is_dir": m.is_dir(),
                    "size": if m.is_dir() { 0 } else { m.len() }
                }));
            }
            NodeRpcReply {
                ok: true,
                payload: Some(json!({
                    "path": p.to_string_lossy(),
                    "entries": entries,
                    "truncated": false
                })),
                error: None,
            }
        }
        NodeRpcOp::SearchFiles(req) => {
            let mut matches = Vec::new();
            let p = root.join("src/bot.py");
            let text = std::fs::read_to_string(&p).unwrap();
            for (i, line) in text.lines().enumerate() {
                if line.contains(&req.pattern) {
                    matches.push(json!({
                        "path": "src/bot.py",
                        "line": i + 1,
                        "text": line
                    }));
                }
            }
            NodeRpcReply {
                ok: true,
                payload: Some(json!({
                    "path": root.to_string_lossy(),
                    "matches": matches,
                    "truncated": false
                })),
                error: None,
            }
        }
        NodeRpcOp::Exec(req) => {
            if req.command.starts_with("git ") {
                return NodeRpcReply {
                    ok: true,
                    payload: Some(json!({
                        "exit_code": 128,
                        "stdout": "",
                        "stderr": "fatal: not a git repository\n",
                        "timed_out": false,
                        "duration_ms": 2
                    })),
                    error: None,
                };
            }
            NodeRpcReply {
                ok: true,
                payload: Some(json!({
                    "exit_code": 0,
                    "stdout": format!("{}\n", req.command),
                    "stderr": "",
                    "timed_out": false,
                    "duration_ms": 5
                })),
                error: None,
            }
        }
        NodeRpcOp::ReadMedia(req) => {
            match crossagents_hub::media::locate(std::path::Path::new(&req.cwd), None, &req.path)
                .and_then(|abs| {
                    crossagents_hub::media::load_chunk(&abs, &req.path, req.offset, req.limit)
                })
            {
                Ok(media) => NodeRpcReply {
                    ok: true,
                    payload: serde_json::to_value(media).ok(),
                    error: None,
                },
                Err(err) => NodeRpcReply {
                    ok: false,
                    payload: None,
                    error: Some(err.to_string()),
                },
            }
        }
        _ => NodeRpcReply {
            ok: false,
            payload: None,
            error: Some("unsupported op in mock node".into()),
        },
    }
}

struct EchoDriver;
struct EchoSession {
    events: mpsc::UnboundedSender<SessionEvent>,
    cwd: String,
}

#[async_trait]
impl Driver for EchoDriver {
    fn name(&self) -> &str {
        "mac-codex"
    }
    fn kind(&self) -> DriverKind {
        DriverKind::CODEX_NATIVE
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            resume: true,
            interrupt: true,
            set_model: true,
            ..Capabilities::default()
        }
    }
    fn models(&self) -> Vec<String> {
        vec!["gpt-5.3-codex".into()]
    }
    async fn open(&self, spec: SessionSpec) -> Result<Box<dyn DriverSession>, CoreError> {
        let _ = spec.events.send(SessionEvent::from(SessionEventKind::Started {
            session_id: "remote-sess-1".into(),
        }));
        Ok(Box::new(EchoSession {
            events: spec.events,
            cwd: spec.agent.cwd.to_string_lossy().into_owned(),
        }))
    }
    async fn resume(
        &self,
        _session_id: &str,
        spec: SessionSpec,
    ) -> Result<Box<dyn DriverSession>, CoreError> {
        self.open(spec).await
    }
}

#[async_trait]
impl DriverSession for EchoSession {
    fn session_id(&self) -> &str {
        "remote-sess-1"
    }
    async fn prompt(&self, text: &str) -> Result<TurnOutcome, CoreError> {
        self.prompt_with(&Prompt::text(text)).await
    }
    async fn prompt_with(&self, prompt: &Prompt) -> Result<TurnOutcome, CoreError> {
        assert!(prompt.attachments.is_empty(), "snapshot must never reach driver as an inline file");
        let path = std::path::Path::new(prompt.text.lines().find_map(|line|line.strip_prefix("snapshot_file: ")).unwrap());
        assert_eq!(path.extension().unwrap(),"md");
        assert!(std::fs::read_to_string(path).unwrap().contains("# Session Snapshot: MacCodex"));
        assert!(!prompt.with_references().contains("# Session Snapshot: MacCodex"));
        let _ = self
            .events
            .send(SessionEvent::from(SessionEventKind::Output {
                stream: OutputStream::Text,
                text: format!("mac-echo[{}]: {}", self.cwd, prompt.text),
            }));
        Ok(TurnOutcome {
            stop_reason: StopReason::EndTurn,
            turn_id: Some("t1".into()),
        })
    }
    async fn interrupt(&self) -> Result<(), CoreError> {
        Ok(())
    }
    async fn shutdown(&self) {}
}

struct TestDriverSource;
impl DriverSource for TestDriverSource {
    fn driver(&self, plugin: &str, _driver: Option<&str>) -> Result<Arc<dyn Driver>, CoreError> {
        if plugin == "mac-codex" {
            Ok(Arc::new(EchoDriver))
        } else {
            Err(CoreError::NotFound {
                kind: "plugin",
                id: plugin.to_owned(),
            })
        }
    }
}

struct TestTransportServer(Mutex<mpsc::UnboundedReceiver<Arc<dyn Transport>>>);
#[async_trait]
impl TransportServer for TestTransportServer {
    async fn accept(&self) -> Option<Arc<dyn Transport>> {
        self.0.lock().await.recv().await
    }
}

struct TestClientTransport {
    out_tx: mpsc::UnboundedSender<String>,
    in_rx: Mutex<mpsc::UnboundedReceiver<String>>,
    closed: watch::Receiver<bool>,
}
#[async_trait]
impl Transport for TestClientTransport {
    async fn send_line(&self, line: String) -> Result<(), TransportError> {
        self.out_tx
            .send(line)
            .map_err(|_| TransportError("closed".into()))
    }
    async fn recv_line(&self) -> Option<String> {
        let mut rx = self.in_rx.lock().await;
        let mut closed = self.closed.clone();
        tokio::select! {
            line = rx.recv() => line,
            _ = closed.wait_for(|c| *c) => None,
        }
    }
}

#[tokio::test]
async fn remote_node_executes_agent_session_and_reports_plugins() {
    let home = tempfile::tempdir().unwrap();
    let cfg = HubConfig::new(Paths::new(home.path().to_path_buf()), 0);
    let hub = crossagents_hub::start(cfg).await.unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Issue a node token for "mac-studio".
    let created: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "mac-studio".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let node_token = created.token;
    let node_id = created.device.id;

    // 2. Start a real NodeService reporting `mac-codex` and bridge it onto SSE + POST /v1/node/frames.
    let mut reg = RegisterInfo::local();
    reg.os = "macos".into();
    reg.capabilities.push(crossagents_node::CAPABILITY_ATTACHMENTS.into());
    reg.hostname = "Mac-Studio.local".into();
    reg.plugins = vec![PluginSnapshot {
        name: "mac-codex".into(),
        installed: true,
        version: Some("0.170.0".into()),
        driver: Some("codex-native".into()),
        models: vec!["gpt-5.3-codex".into()],
        efforts: vec!["medium".into(), "high".into()],
        efforts_by_model: BTreeMap::new(),
        capabilities: Some(EchoDriver.capabilities()),
    }];

    let (accept_tx, accept_rx) = mpsc::unbounded_channel();
    let service = NodeService::new(Arc::new(TestDriverSource)).with_register(reg);
    let service_task = tokio::spawn(service.run(Arc::new(TestTransportServer(Mutex::new(accept_rx)))));

    let resp = http
        .get(format!(
            "{base}/v1/node/stream?os=macos&arch=aarch64&hostname=Mac-Studio.local&shell=zsh&cwd=/Users/link/Dev&chats_dir=/Users/link/.crossagents/chats&version=0.3.6"
        ))
        .bearer_auth(&node_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let (in_tx, in_rx) = mpsc::unbounded_channel::<String>();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let (close_tx, close_rx) = watch::channel(false);
    accept_tx
        .send(Arc::new(TestClientTransport {
            out_tx,
            in_rx: Mutex::new(in_rx),
            closed: close_rx.clone(),
        }))
        .unwrap();

    let writer_task = {
        let http = http.clone();
        let base = base.clone();
        let token = node_token.clone();
        tokio::spawn(async move {
            while let Some(line) = out_rx.recv().await {
                let _ = http
                    .post(format!("{base}/v1/node/frames"))
                    .bearer_auth(&token)
                    .body(line)
                    .send()
                    .await;
            }
        })
    };
    let reader_task = tokio::spawn(async move {
        let mut stream = resp.bytes_stream();
        let mut buf = String::new();
        let mut ev = String::new();
        while let Some(Ok(bytes)) = stream.next().await {
            buf.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].trim_end_matches('\r').to_owned();
                buf.drain(..=pos);
                if line.is_empty() {
                    ev.clear();
                    continue;
                }
                if let Some(e) = line.strip_prefix("event:") {
                    ev = e.trim().to_owned();
                } else if let Some(d) = line.strip_prefix("data:")
                    && ev == "frame"
                {
                    let _ = in_tx.send(d.trim().to_owned());
                }
            }
        }
    });

    // 3. Wait until GET /v1/plugins?node=mac-studio returns `mac-codex`.
    let mut plugins = Vec::new();
    for _ in 0..40 {
        let resp: ListPluginsResponse = http
            .get(format!("{base}/v1/plugins?node=mac-studio"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        if !resp.plugins.is_empty() {
            plugins = resp.plugins;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(plugins.len(), 1);
    assert_eq!(plugins[0].name, "mac-codex");
    assert_eq!(plugins[0].models, vec!["gpt-5.3-codex".to_owned()]);

    // 4. Create an agent on `mac-studio` with a macOS path that doesn't exist on Windows!
    let agent: Agent = http
        .post(format!("{base}/v1/agents"))
        .bearer_auth(&hub.token)
        .json(&CreateAgentRequest {
            name: Some("MacCodex".into()),
            topic: Some("Remote test".into()),
            plugin: "mac-codex".into(),
            driver: None,
            model: Some("gpt-5.3-codex".into()),
            role: None,
            cwd: "/Users/link/Dev/MyApp".into(),
            config: serde_json::json!({}),
            profile: Default::default(),
            worktree: None,
            node: Some("mac-studio".into()),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agent.node.as_deref(), Some(node_id.as_str()));
    assert_eq!(agent.cwd.to_string_lossy(), "/Users/link/Dev/MyApp");

    // 5. Send a message and confirm the remote node runs it and the transcript records the reply!
    http.post(format!("{base}/v1/agents/{}/messages", agent.id))
        .bearer_auth(&hub.token)
        .json(&SendMessageRequest {
            text: "hello from windows".into(),
            now: None,
            steer: None,
            attachments: None,
            session_refs: Some(vec![crossagents_api_types::SessionRefInput {
                agent: agent.id.to_string(),
                mode: Some("pointer".into()),
            }]),
            client_message_id: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let mut replied = false;
    for _ in 0..60 {
        let tr: Transcript = http
            .get(format!("{base}/v1/agents/{}/transcript", agent.id))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let text = serde_json::to_string(&tr).unwrap();
        if text.contains("mac-echo[/Users/link/Dev/MyApp]: hello from windows") {
            replied = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(replied, "remote node reply never appeared in hub transcript");

    // 6. Disconnect the node and confirm it still shows in GET /v1/nodes as offline (`online: false`).
    let _ = close_tx.send(true);
    reader_task.abort();
    writer_task.abort();
    service_task.abort();

    let mut offline_seen = false;
    for _ in 0..40 {
        let list: ListNodesResponse = http
            .get(format!("{base}/v1/nodes"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list
            .nodes
            .iter()
            .any(|n| n.id == node_id && !n.online && !n.local)
        {
            offline_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(offline_seen, "disconnected node should still be listed as offline");

    hub.shutdown();
    let _ = hub.wait().await;
}

#[tokio::test]
async fn write_client_device_can_connect_as_node_and_read_client_is_forbidden() {
    use crossagents_api_types::DeviceLevel;

    let home = tempfile::tempdir().unwrap();
    let cfg = HubConfig::new(Paths::new(home.path().to_path_buf()), 0);
    let hub = crossagents_hub::start(cfg).await.unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // A read-only client device must NOT be allowed to register as an execution node.
    let read_dev: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "mac-readonly".into(),
            kind: Some(DeviceKind::Client),
            level: Some(DeviceLevel::Read),
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let denied = http
        .get(format!("{base}/v1/node/stream?os=macos&arch=aarch64"))
        .bearer_auth(&read_dev.token)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status().as_u16(), 403);

    // A normal paired desktop client (`kind: client, level: write`) can connect directly to
    // `/v1/node/stream` so pairing the GUI once automatically brings its local CLIs online.
    let client_dev: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "Link-MacBook".into(),
            kind: Some(DeviceKind::Client),
            level: Some(DeviceLevel::Write),
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let resp = http
        .get(format!(
            "{base}/v1/node/stream?os=macos&arch=aarch64&hostname=Link-MacBook.local&shell=zsh&version=0.3.8"
        ))
        .bearer_auth(&client_dev.token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let mut seen_online = false;
    for _ in 0..30 {
        let list: ListNodesResponse = http
            .get(format!("{base}/v1/nodes"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list
            .nodes
            .iter()
            .any(|n| n.id == client_dev.device.id && n.name == "Link-MacBook" && n.online)
        {
            seen_online = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen_online, "write client device should appear online in GET /v1/nodes");

    // Dropping the stream marks the client node offline while keeping it listed.
    drop(resp);
    let mut seen_offline = false;
    for _ in 0..40 {
        let list: ListNodesResponse = http
            .get(format!("{base}/v1/nodes"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list
            .nodes
            .iter()
            .any(|n| n.id == client_dev.device.id && !n.online)
        {
            seen_offline = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen_offline, "disconnected client node should remain listed as offline");

    hub.shutdown();
    let _ = hub.wait().await;
}

#[tokio::test]
async fn user_profile_accepts_raw_base64_and_data_url_avatars() {
    use crossagents_api_types::UserProfile;

    let home = tempfile::tempdir().unwrap();
    let cfg = HubConfig::new(Paths::new(home.path().to_path_buf()), 0);
    let hub = crossagents_hub::start(cfg).await.unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // Minimal valid 1x1 PNG header + bytes.
    const PNG_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    // Legacy GUI clients send raw base64 without the `data:image/...;base64,` prefix.
    let saved: UserProfile = http
        .post(format!("{base}/v1/profile"))
        .bearer_auth(&hub.token)
        .json(&UserProfile {
            name: "Link".into(),
            avatar: Some(PNG_B64.into()),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved.name, "Link");
    assert_eq!(
        saved.avatar.as_deref(),
        Some(format!("data:image/png;base64,{PNG_B64}").as_str())
    );

    // Full data URLs (including PNG fallback from macOS WKWebView) also normalize cleanly.
    let saved2: UserProfile = http
        .post(format!("{base}/v1/profile"))
        .bearer_auth(&hub.token)
        .json(&UserProfile {
            name: "Link".into(),
            avatar: Some(format!("data:image/png;base64,{PNG_B64}")),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        saved2.avatar.as_deref(),
        Some(format!("data:image/png;base64,{PNG_B64}").as_str())
    );

    // Non-image / SVG payloads must still be rejected.
    let bad = http
        .post(format!("{base}/v1/profile"))
        .bearer_auth(&hub.token)
        .json(&UserProfile {
            name: "Link".into(),
            avatar: Some("data:image/svg+xml;base64,PHN2Zz48L3N2Zz4=".into()),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status().as_u16(), 400);

    hub.shutdown();
    let _ = hub.wait().await;
}

#[tokio::test]
async fn remote_agent_files_and_node_dirs_end_to_end() {
    use crossagents_api_types::{
        FileContentResponse, FileKind, FileSearchResponse, FileTreeResponse, NodeDirsResponse,
        ResolvePathsRequest, ResolvePathsResponse,
    };

    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(work.path().join("src")).unwrap();
    std::fs::write(work.path().join("README.md"), "# Hello Mac\n").unwrap();
    std::fs::write(work.path().join("src").join("main.rs"), "fn main() {}\n").unwrap();

    let cfg = HubConfig::new(Paths::new(home.path().to_path_buf()), 0);
    let hub = crossagents_hub::start(cfg).await.unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Browse local hub dirs (`GET /v1/nodes/local/dirs`).
    let local_dirs: NodeDirsResponse = http
        .get(format!(
            "{base}/v1/nodes/local/dirs?path={}",
            work.path().to_string_lossy()
        ))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(local_dirs.node, "local");
    assert!(local_dirs.dirs.iter().any(|d| d.name == "src"));

    // 2. Connect a simulated remote node handling file RPCs against `work`.
    let created: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "mac-files".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let node_token = created.token;
    let node_id = created.device.id;
    let work_str = work.path().to_string_lossy().replace('\\', "/");
    let resp = http
        .get(format!(
            "{base}/v1/node/stream?os=macos&arch=aarch64&hostname=mac-files.local&shell=zsh&cwd={work_str}&version=0.3.9"
        ))
        .bearer_auth(&node_token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let node_task = {
        let http = http.clone();
        let base = base.clone();
        let token = node_token.clone();
        let root = work.path().to_path_buf();
        tokio::spawn(async move {
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut event = String::new();
            while let Some(Ok(bytes)) = stream.next().await {
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_owned();
                    buf.drain(..=pos);
                    if line.is_empty() {
                        event.clear();
                        continue;
                    }
                    if let Some(ev) = line.strip_prefix("event:") {
                        event = ev.trim().to_owned();
                    } else if let Some(data) = line.strip_prefix("data:")
                        && event == "call"
                        && let Ok(call) = serde_json::from_str::<NodeRpcCall>(data.trim())
                    {
                        let reply = handle_mock_node_op(&root, call.op);
                        let _ = http
                            .post(format!("{base}/v1/node/results/{}", call.call_id))
                            .bearer_auth(&token)
                            .json(&reply)
                            .send()
                            .await;
                    }
                }
            }
        })
    };

    for _ in 0..30 {
        let list: ListNodesResponse = http
            .get(format!("{base}/v1/nodes"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list.nodes.iter().any(|n| n.id == node_id && n.online) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 3. Browse remote node dirs (`GET /v1/nodes/{node}/dirs`).
    let remote_dirs: NodeDirsResponse = http
        .get(format!("{base}/v1/nodes/{node_id}/dirs"))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(remote_dirs.node, "mac-files");
    assert!(remote_dirs.dirs.iter().any(|d| d.name == "src"));

    // 4. Create a remote agent and verify all read-only file endpoints route to the remote node.
    let agent: Agent = http
        .post(format!("{base}/v1/agents"))
        .bearer_auth(&hub.token)
        .json(&CreateAgentRequest {
            name: Some("mac-browser".into()),
            plugin: "codex".into(),
            driver: None,
            model: None,
            role: None,
            cwd: work_str.clone(),
            node: Some(node_id.clone()),
            worktree: None,
            config: serde_json::json!({}),
            profile: Default::default(),
            topic: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let tree: FileTreeResponse = http
        .get(format!("{base}/v1/agents/{}/files/tree", agent.id))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(tree.entries.iter().any(|e| e.path == "src" && e.kind == FileKind::Dir));
    assert!(tree.entries.iter().any(|e| e.path == "README.md" && e.kind == FileKind::File));

    let content: FileContentResponse = http
        .get(format!(
            "{base}/v1/agents/{}/files/content?path=src/main.rs",
            agent.id
        ))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!content.binary);
    assert_eq!(content.text.as_deref(), Some("fn main() {}"));

    let search: FileSearchResponse = http
        .get(format!("{base}/v1/agents/{}/files/search?q=main", agent.id))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(search.paths.iter().any(|p| p == "src/main.rs"));

    let resolved: ResolvePathsResponse = http
        .post(format!("{base}/v1/agents/{}/files/resolve", agent.id))
        .bearer_auth(&hub.token)
        .json(&ResolvePathsRequest {
            paths: vec!["src/main.rs".into(), "nope.txt".into()],
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resolved.entries[0].path.as_deref(), Some("src/main.rs"));
    assert_eq!(resolved.entries[0].kind, Some(FileKind::File));
    assert_eq!(resolved.entries[1].path, None);

    // Path traversal must be refused.
    let bad_tree = http
        .get(format!("{base}/v1/agents/{}/files/tree?path=../escape", agent.id))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_tree.status().as_u16(), 400);

    node_task.abort();
    hub.shutdown();
    let _ = hub.wait().await;
}

#[tokio::test]
async fn device_level_promotion_takes_effect_immediately_without_reconnect() {
    use crossagents_api_types::{Device, DeviceLevel, SetDeviceLevelRequest};

    let home = tempfile::tempdir().unwrap();
    let cfg = HubConfig::new(Paths::new(home.path().to_path_buf()), 0);
    let hub = crossagents_hub::start(cfg).await.unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Issue a write-level client device (same as default pairing code).
    let created: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "travel-mac".into(),
            kind: Some(DeviceKind::Client),
            level: Some(DeviceLevel::Write),
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = created.token;
    let id = created.device.id;

    // 2. While write-level, admin routes like GET /v1/terminals and level-change are 403.
    let denied_term = http
        .get(format!("{base}/v1/terminals"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_term.status().as_u16(), 403);
    let denied_self_promote = http
        .post(format!("{base}/v1/devices/{id}/level"))
        .bearer_auth(&token)
        .json(&SetDeviceLevelRequest {
            level: DeviceLevel::Admin,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(denied_self_promote.status().as_u16(), 403);

    // 3. Hub admin promotes the device to `admin`.
    let promoted: Device = http
        .post(format!("{base}/v1/devices/{id}/level"))
        .bearer_auth(&hub.token)
        .json(&SetDeviceLevelRequest {
            level: DeviceLevel::Admin,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(promoted.level, DeviceLevel::Admin);

    // 4. The SAME token immediately accesses admin routes without waiting for cache TTL.
    let allowed_term = http
        .get(format!("{base}/v1/terminals"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed_term.status().as_u16(), 200);

    // 5. Demoting back to read immediately blocks write/admin routes.
    let demoted: Device = http
        .post(format!("{base}/v1/devices/{id}/level"))
        .bearer_auth(&hub.token)
        .json(&SetDeviceLevelRequest {
            level: DeviceLevel::Read,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(demoted.level, DeviceLevel::Read);
    let denied_after = http
        .get(format!("{base}/v1/terminals"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(denied_after.status().as_u16(), 403);

    hub.shutdown();
    let _ = hub.wait().await;
}

#[tokio::test]
async fn p0_persisted_snapshots_proxy_sanitization_and_incremental_models_survive_restart() {
    use crossagents_api_types::{
        AccountQuota, NodePluginInfo, NodeSnapshotUpload, PluginInfo, QuotaResponse,
        SetPluginModelsRequest,
    };
    use crossagents_core::{Account, AccountStatus};

    let home = tempfile::tempdir().unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // Start Hub #1.
    let hub1 = crossagents_hub::start(HubConfig::new(Paths::new(home.path().to_path_buf()), 0))
        .await
        .unwrap();
    let base1 = format!("http://{}", hub1.addr);

    // Issue two remote node devices: `win-dev` and `mac-dev`.
    let win: CreateDeviceResponse = http
        .post(format!("{base1}/v1/devices"))
        .bearer_auth(&hub1.token)
        .json(&CreateDeviceRequest {
            name: "win-dev".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mac: CreateDeviceResponse = http
        .post(format!("{base1}/v1/devices"))
        .bearer_auth(&hub1.token)
        .json(&CreateDeviceRequest {
            name: "mac-dev".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    // Connect both SSE streams so both nodes register.
    let win_resp = http
        .get(format!(
            "{base1}/v1/node/stream?os=windows&arch=x86_64&hostname=DESKTOP-WIN&shell=powershell&version=0.4.4"
        ))
        .bearer_auth(&win.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let win_task = tokio::spawn(async move {
        let mut s = win_resp.bytes_stream();
        while let Some(Ok(_)) = s.next().await {}
    });
    let mac_resp = http
        .get(format!(
            "{base1}/v1/node/stream?os=macos&arch=aarch64&hostname=MACBOOK&shell=zsh&version=0.4.4"
        ))
        .bearer_auth(&mac.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mac_task = tokio::spawn(async move {
        let mut s = mac_resp.bytes_stream();
        while let Some(Ok(_)) = s.next().await {}
    });

    // Wait for both nodes to appear online.
    for _ in 0..40 {
        let list: ListNodesResponse = http
            .get(format!("{base1}/v1/nodes"))
            .bearer_auth(&hub1.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list.nodes.iter().any(|n| n.id == win.device.id && n.online)
            && list.nodes.iter().any(|n| n.id == mac.device.id && n.online)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Upload sanitized snapshots for both nodes, including a proxy URL with embedded credentials.
    let win_account = Account {
        id: "codex-work".into(),
        provider: "codex".into(),
        label: "Windows Work".into(),
        home: std::path::PathBuf::from("C:\\Users\\link\\.codex"),
        proxy: Some("http://alice:super-secret@127.0.0.1:7890".into()),
        egress: None,
        codebuddy_site: None,
        created_at: chrono::Utc::now(),
    };
    http.post(format!("{base1}/v1/node/snapshot"))
        .bearer_auth(&win.token)
        .json(&NodeSnapshotUpload {
            capabilities: Some(vec![
                "accounts".into(),
                "account_binding".into(),
                "plugin_ops".into(),
                "terminal".into(),
                "workspaces".into(),
            ]),
            plugins: Some(vec![NodePluginInfo {
                name: "codex".into(),
                installed: true,
                version: Some("0.115.0".into()),
                driver: Some("codex-app-server".into()),
                models: vec!["gpt-5.3".into(), "gpt-5.4-win".into()],
                efforts: vec!["low".into(), "high".into()],
                efforts_by_model: BTreeMap::new(),
            }]),
            accounts: Some(vec![AccountQuota {
                account: win_account,
                status: AccountStatus {
                    logged_in: true,
                    auth_mode: Some("chatgpt".into()),
                    email: Some("win@example.com".into()),
                    plan: Some("pro".into()),
                    ..Default::default()
                },
                models: vec![],
                agents: vec![],
                egress: None,
                at_risk: None,
                egress_block: None,
                node: None,
                node_name: None,
                node_online: None,
                observed_at: None,
            }]),
            observed_at: Some(chrono::Utc::now()),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    http.post(format!("{base1}/v1/node/snapshot"))
        .bearer_auth(&mac.token)
        .json(&NodeSnapshotUpload {
            capabilities: Some(vec!["accounts".into(), "account_binding".into()]),
            plugins: Some(vec![NodePluginInfo {
                name: "codex".into(),
                installed: true,
                version: Some("0.115.0".into()),
                driver: Some("codex-app-server".into()),
                models: vec!["gpt-5.3".into(), "gpt-5.4-mac".into()],
                efforts: vec![],
                efforts_by_model: BTreeMap::new(),
            }]),
            accounts: Some(vec![]),
            observed_at: Some(chrono::Utc::now()),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Incrementally disable `gpt-5.3` from the Windows node context:
    // Windows keeps `gpt-5.4-win`, and Mac's unseen `gpt-5.4-mac` must NOT be clobbered!
    let updated_win: PluginInfo = http
        .post(format!("{base1}/v1/plugins/codex/models?node={}", win.device.id))
        .bearer_auth(&hub1.token)
        .json(&SetPluginModelsRequest {
            shown: None,
            enable: None,
            disable: Some(vec!["gpt-5.3".into()]),
            node: Some(win.device.id.clone()),
            reset: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated_win.models, vec!["gpt-5.4-win".to_owned()]);
    assert_eq!(
        updated_win.all_models,
        vec!["gpt-5.3".to_owned(), "gpt-5.4-win".to_owned()]
    );

    let mac_plugins: ListPluginsResponse = http
        .get(format!("{base1}/v1/plugins?node={}", mac.device.id))
        .bearer_auth(&hub1.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mac_codex = mac_plugins.plugins.iter().find(|p| p.name == "codex").unwrap();
    assert_eq!(mac_codex.models, vec!["gpt-5.4-mac".to_owned()]);

    // Verify aggregated quota includes Windows account with credentials stripped from proxy URL.
    let quota1: QuotaResponse = http
        .get(format!("{base1}/v1/quota"))
        .bearer_auth(&hub1.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let win_q = quota1
        .accounts
        .iter()
        .find(|a| a.node.as_deref() == Some(win.device.id.as_str()) && a.account.id == "codex-work")
        .expect("win-dev account should appear in aggregated quota");
    assert_eq!(win_q.node_name.as_deref(), Some("win-dev"));
    assert_eq!(win_q.node_online, Some(true));
    assert!(win_q.observed_at.is_some());
    assert_eq!(
        win_q.account.proxy.as_deref(),
        Some("http://127.0.0.1:7890"),
        "proxy user:pass credentials must be stripped before storing/returning"
    );

    // Shut down nodes and restart Hub #2 on the exact same directory to verify SQLite snapshot hydration!
    win_task.abort();
    mac_task.abort();
    hub1.shutdown();
    let _ = hub1.wait().await;

    let hub2 = crossagents_hub::start(HubConfig::new(Paths::new(home.path().to_path_buf()), 0))
        .await
        .unwrap();
    let base2 = format!("http://{}", hub2.addr);

    // While `win-dev` is offline after Hub restart:
    // - `GET /v1/nodes` retains its cached plugins & capabilities (`online: false`).
    // - `GET /v1/plugins?node=win-dev` serves the cached plugins filtered by `models.json`.
    // - `GET /v1/quota` still surfaces its last snapshot with `node_online: Some(false)`.
    let nodes2: ListNodesResponse = http
        .get(format!("{base2}/v1/nodes"))
        .bearer_auth(&hub2.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let win_node2 = nodes2.nodes.iter().find(|n| n.id == win.device.id).unwrap();
    assert!(!win_node2.online);
    assert!(win_node2.plugins.iter().any(|p| p.name == "codex" && p.installed));
    assert!(win_node2.capabilities.iter().any(|c| c == "account_binding"));

    let win_plugins2: ListPluginsResponse = http
        .get(format!("{base2}/v1/plugins?node={}", win.device.id))
        .bearer_auth(&hub2.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let win_codex2 = win_plugins2.plugins.iter().find(|p| p.name == "codex").unwrap();
    assert_eq!(win_codex2.models, vec!["gpt-5.4-win".to_owned()]);

    let quota2: QuotaResponse = http
        .get(format!("{base2}/v1/quota"))
        .bearer_auth(&hub2.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let win_q2 = quota2
        .accounts
        .iter()
        .find(|a| a.node.as_deref() == Some(win.device.id.as_str()) && a.account.id == "codex-work")
        .expect("offline persisted snapshot should survive Hub restart");
    assert_eq!(win_q2.node_online, Some(false));

    // Revoking the device must purge the persisted snapshot immediately.
    http.delete(format!("{base2}/v1/devices/{}", win.device.id))
        .bearer_auth(&hub2.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let quota3: QuotaResponse = http
        .get(format!("{base2}/v1/quota"))
        .bearer_auth(&hub2.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !quota3
            .accounts
            .iter()
            .any(|a| a.node.as_deref() == Some(win.device.id.as_str())),
        "revoking a device must purge its cached accounts snapshot"
    );

    hub2.shutdown();
    let _ = hub2.wait().await;
}

#[tokio::test]
async fn p1_p2_account_binding_guardrail_remote_terminal_and_remote_worktree() {
    use crossagents_api_types::{
        AccountQuota, CreateTerminalRequest, ListTerminalsResponse, NodeChatWorktreeResponse,
        NodePluginInfo, NodeSnapshotUpload, NodeWorkspaceOp, TerminalInfo, TerminalInputRequest,
        TerminalInputResponse, TerminalTier,
    };
    use crossagents_core::{Account, AccountStatus};

    let home = tempfile::tempdir().unwrap();
    let hub = crossagents_hub::start(HubConfig::new(Paths::new(home.path().to_path_buf()), 0))
        .await
        .unwrap();
    let base = format!("http://{}", hub.addr);
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    // 1. Legacy node (advertises NO `account_binding` capability).
    let legacy: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "legacy-node".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let legacy_resp = http
        .get(format!(
            "{base}/v1/node/stream?os=linux&arch=x86_64&hostname=old&shell=bash&version=0.3.20"
        ))
        .bearer_auth(&legacy.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let legacy_task = tokio::spawn(async move {
        let mut s = legacy_resp.bytes_stream();
        while let Some(Ok(_)) = s.next().await {}
    });

    // 2. Capable node (advertises `account_binding`, `accounts`, `terminal`, `workspaces`).
    let cap: CreateDeviceResponse = http
        .post(format!("{base}/v1/devices"))
        .bearer_auth(&hub.token)
        .json(&CreateDeviceRequest {
            name: "cap-node".into(),
            kind: Some(DeviceKind::Node),
            level: None,
            os: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let cap_resp = http
        .get(format!(
            "{base}/v1/node/stream?os=windows&arch=x86_64&hostname=CAP-WIN&shell=powershell&version=0.4.4"
        ))
        .bearer_auth(&cap.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // Mock terminal state inside `cap-node`.
    let remote_terms: Arc<Mutex<Vec<TerminalInfo>>> = Arc::new(Mutex::new(Vec::new()));
    let cap_task = {
        let http = http.clone();
        let base = base.clone();
        let token = cap.token.clone();
        let remote_terms = remote_terms.clone();
        tokio::spawn(async move {
            let mut stream = cap_resp.bytes_stream();
            let mut buf = String::new();
            let mut event = String::new();
            while let Some(Ok(bytes)) = stream.next().await {
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_owned();
                    buf.drain(..=pos);
                    if line.is_empty() {
                        event.clear();
                        continue;
                    }
                    if let Some(ev) = line.strip_prefix("event:") {
                        event = ev.trim().to_owned();
                        continue;
                    }
                    if let Some(data) = line.strip_prefix("data:")
                        && event == "call"
                    {
                        let call: NodeRpcCall = serde_json::from_str(data.trim()).unwrap();
                        let reply = match call.op {
                            NodeRpcOp::TerminalCreate(req) => {
                                let info = TerminalInfo {
                                    id: "remote-term-1".into(),
                                    tier: req.tier.unwrap_or(TerminalTier::User),
                                    owner_agent: req.owner_agent,
                                    project: req.project,
                                    cwd: req.cwd,
                                    shell: "powershell".into(),
                                    cols: req.cols,
                                    rows: req.rows,
                                    created_at: chrono::Utc::now(),
                                    exited: false,
                                    exit_code: None,
                                    connections: 0,
                                    node: None,
                                };
                                remote_terms.lock().await.push(info.clone());
                                NodeRpcReply {
                                    ok: true,
                                    payload: serde_json::to_value(info).ok(),
                                    error: None,
                                }
                            }
                            NodeRpcOp::TerminalList { .. } => {
                                let list = ListTerminalsResponse {
                                    terminals: remote_terms.lock().await.clone(),
                                };
                                NodeRpcReply {
                                    ok: true,
                                    payload: serde_json::to_value(list).ok(),
                                    error: None,
                                }
                            }
                            NodeRpcOp::TerminalInput { req, .. } => NodeRpcReply {
                                ok: true,
                                payload: serde_json::to_value(TerminalInputResponse {
                                    acked: req.seq,
                                })
                                .ok(),
                                error: None,
                            },
                            NodeRpcOp::TerminalClose { id } => {
                                remote_terms.lock().await.retain(|t| t.id != id);
                                NodeRpcReply {
                                    ok: true,
                                    payload: Some(json!({ "ok": true })),
                                    error: None,
                                }
                            }
                            NodeRpcOp::Workspace(NodeWorkspaceOp::ChatWorktreeCreate {
                                repo,
                                short_id,
                            }) => {
                                let branch = format!("chat/{short_id}");
                                NodeRpcReply {
                                    ok: true,
                                    payload: serde_json::to_value(NodeChatWorktreeResponse {
                                        path: format!("{repo}\\.wt\\{short_id}"),
                                        branch,
                                        repo,
                                    })
                                    .ok(),
                                    error: None,
                                }
                            }
                            _ => NodeRpcReply {
                                ok: false,
                                payload: None,
                                error: Some("unexpected op".into()),
                            },
                        };
                        let _ = http
                            .post(format!("{base}/v1/node/results/{}", call.call_id))
                            .bearer_auth(&token)
                            .json(&reply)
                            .send()
                            .await;
                    }
                }
            }
        })
    };

    // Wait for both nodes to register.
    for _ in 0..40 {
        let list: ListNodesResponse = http
            .get(format!("{base}/v1/nodes"))
            .bearer_auth(&hub.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if list.nodes.iter().any(|n| n.id == legacy.device.id && n.online)
            && list.nodes.iter().any(|n| n.id == cap.device.id && n.online)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Upload capabilities + account snapshot for `cap-node`.
    http.post(format!("{base}/v1/node/snapshot"))
        .bearer_auth(&cap.token)
        .json(&NodeSnapshotUpload {
            capabilities: Some(vec![
                "accounts".into(),
                "account_binding".into(),
                "terminal".into(),
                "workspaces".into(),
            ]),
            plugins: Some(vec![NodePluginInfo {
                name: "codex".into(),
                installed: true,
                version: Some("0.115.0".into()),
                driver: Some("codex-app-server".into()),
                models: vec!["gpt-5.4".into()],
                efforts: vec![],
                efforts_by_model: BTreeMap::new(),
            }]),
            accounts: Some(vec![AccountQuota {
                account: Account {
                    id: "work-codex".into(),
                    provider: "codex".into(),
                    label: "Work Codex".into(),
                    home: std::path::PathBuf::from("C:\\Users\\link\\.codex-work"),
                    proxy: None,
                    egress: None,
                    codebuddy_site: None,
                    created_at: chrono::Utc::now(),
                },
                status: AccountStatus {
                    logged_in: true,
                    ..Default::default()
                },
                models: vec![],
                agents: vec![],
                egress: None,
                at_risk: None,
                egress_block: None,
                node: None,
                node_name: None,
                node_online: None,
                observed_at: None,
            }]),
            observed_at: Some(chrono::Utc::now()),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    // A. Explicit account binding on legacy node (lacking `account_binding`) MUST be refused!
    let refused = http
        .post(format!("{base}/v1/agents"))
        .bearer_auth(&hub.token)
        .json(&CreateAgentRequest {
            name: Some("legacy-bound".into()),
            plugin: "codex".into(),
            driver: None,
            model: Some("gpt-5.4".into()),
            role: None,
            cwd: "/tmp/proj".into(),
            node: Some(legacy.device.id.clone()),
            worktree: Some(false),
            config: json!({ "account": "work-codex" }),
            profile: Default::default(),
            topic: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status().as_u16(), 400);
    let refused_body = refused.text().await.unwrap();
    assert!(
        refused_body.contains("不支持多账号隔离绑定") && refused_body.contains("work-codex"),
        "expected refusal to explain missing account binding support, got: {refused_body}"
    );

    // B. Explicit account binding + remote chat worktree on `cap-node` succeeds and resolves worktree cwd!
    let created_agent: Agent = http
        .post(format!("{base}/v1/agents"))
        .bearer_auth(&hub.token)
        .json(&CreateAgentRequest {
            name: Some("cap-bound".into()),
            plugin: "codex".into(),
            driver: None,
            model: Some("gpt-5.4".into()),
            role: None,
            cwd: "C:\\work\\repo".into(),
            node: Some(cap.device.id.clone()),
            worktree: Some(true),
            config: json!({ "account": "work-codex" }),
            profile: Default::default(),
            topic: None,
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created_agent.node.as_deref(), Some(cap.device.id.as_str()));
    assert!(
        created_agent.cwd.to_string_lossy().contains(".wt"),
        "expected remote worktree cwd, got: {}",
        created_agent.cwd.display()
    );

    // C. Remote terminal create -> list -> input -> close transparently routes to `cap-node`!
    let term: TerminalInfo = http
        .post(format!("{base}/v1/terminals"))
        .bearer_auth(&hub.token)
        .json(&CreateTerminalRequest {
            cwd: "C:\\work\\repo".into(),
            project: Some("repo".into()),
            tier: Some(TerminalTier::User),
            owner_agent: None,
            cols: 100,
            rows: 30,
            node: Some(cap.device.id.clone()),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(term.id, "remote-term-1");
    assert_eq!(term.node.as_deref(), Some(cap.device.id.as_str()));

    let listed: ListTerminalsResponse = http
        .get(format!("{base}/v1/terminals"))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(listed.terminals.iter().any(|t| t.id == "remote-term-1"));

    let input_resp: TerminalInputResponse = http
        .post(format!("{base}/v1/terminals/remote-term-1/input"))
        .bearer_auth(&hub.token)
        .json(&TerminalInputRequest {
            connection: "conn-1".into(),
            seq: 7,
            data: "echo hi\r".into(),
        })
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(input_resp.acked, 7);

    http.delete(format!("{base}/v1/terminals/remote-term-1"))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let listed_after: ListTerminalsResponse = http
        .get(format!("{base}/v1/terminals"))
        .bearer_auth(&hub.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!listed_after.terminals.iter().any(|t| t.id == "remote-term-1"));

    legacy_task.abort();
    cap_task.abort();
    hub.shutdown();
    let _ = hub.wait().await;
}
