//! A hub whose `codex` plugin runs on the `codex-native` driver (the mock app-server).

mod common;

use common::{MOCK_AGENT, TestHub};
use crossagents_api_types::EventKind;
use crossagents_core::{DriverKind, McpServerSpec};
use crossagents_plugins::PluginConfig;
use serde_json::{Value, json};

#[tokio::test]
async fn codex_native_through_the_hub() {
    let t = TestHub::start_with(|config| {
        config.plugins.insert(
            "codex".into(),
            PluginConfig {
                driver: Some(DriverKind::CODEX_NATIVE),
                native_command: vec![MOCK_AGENT.into(), "app-server".into()],
                ..PluginConfig::default()
            },
        );
    })
    .await;

    let plugins: Value = t.get("/v1/plugins").await.json().await.unwrap();
    let codex = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "codex")
        .unwrap();
    assert_eq!(codex["driver"], "codex-native");
    assert_eq!(codex["capabilities"]["resume"], true);
    assert_eq!(codex["capabilities"]["revert_files"], false);
    let mock = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "mock")
        .unwrap();
    assert_eq!(mock["driver"], "acp-generic");

    // The account's home becomes the app-server's CODEX_HOME (M5 isolation).
    let account_home = tempfile::tempdir().unwrap();
    let resp = t
        .post(
            "/v1/accounts",
            json!({ "id": "cx-acct", "provider": "codex", "home": account_home.path().display().to_string() }),
        )
        .await;
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let resp = t
        .post(
            "/v1/agents",
            json!({ "name": "cx", "plugin": "codex", "model": "mock-codex", "role": "worker",
                    "cwd": t.home.path().display().to_string(), "config": { "account": "cx-acct" } }),
        )
        .await;
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());

    let mut w = t.watch().await;
    t.send("cx", "hi [mcp] [env CODEX_HOME]").await;
    w.until("turn completed", |e| {
        matches!(e.kind, EventKind::AgentTurnCompleted { .. })
    })
    .await;
    let output = w.output();
    // `crossagents mcp` is mounted with its URL and token, tools approved.
    assert!(output.contains("mcp=crossagents:approve:2"), "{output}");
    assert!(
        output.contains(&format!("env CODEX_HOME={}", account_home.path().display())),
        "{output}"
    );
    assert!(
        output.contains("echo(model=mock-codex,effort=medium): hi"),
        "{output}"
    );
    // The thread id is recorded for usage attribution, and usage is reported.
    assert!(w.seen.iter().any(|e| matches!(&e.kind,
        EventKind::AgentSessionStarted { session_id, .. } if session_id.starts_with("thread-"))));
    assert!(
        w.seen
            .iter()
            .any(|e| matches!(&e.kind, EventKind::AgentUsage { used: 1100, .. }))
    );

    for (model, expected) in [
        (Some("mock-codex-mini"), "mock-codex-mini"),
        (None, "mock-codex"),
    ] {
        let response = t.post("/v1/agents/cx/model", json!({"model": model})).await;
        assert!(response.status().is_success());
        let stored: Value = response.json().await.unwrap();
        assert_eq!(stored["model"], json!(model));
        let mut next = t.watch().await;
        t.send("cx", "[history]").await;
        next.until("model switch", |event| {
            matches!(event.kind, EventKind::AgentTurnCompleted { .. })
        })
        .await;
        let output = next.output();
        assert!(
            output.contains(&format!("echo(model={expected},")),
            "{output}"
        );
        assert!(output.contains("history=hi"), "{output}");
    }

    // An unknown driver is refused.
    let resp = t
        .post(
            "/v1/agents",
            json!({ "name": "bad", "plugin": "codex", "driver": "codex-turbo", "role": "worker",
                    "cwd": t.home.path().display().to_string() }),
        )
        .await;
    assert_eq!(resp.status(), 400);
    t.hub.shutdown();
}

/// `[mcp.<name>]` servers are mounted into every session, after the collaboration one.
#[tokio::test]
async fn extra_mcp_servers_ride_along_with_the_collaboration_one() {
    let t = TestHub::start_with(|config| {
        config.plugins.insert(
            "codex".into(),
            PluginConfig {
                driver: Some(DriverKind::CODEX_NATIVE),
                native_command: vec![MOCK_AGENT.into(), "app-server".into()],
                ..PluginConfig::default()
            },
        );
        config.mcp_servers = vec![McpServerSpec {
            name: "doubao".into(),
            command: std::path::PathBuf::from("node"),
            args: vec!["server.mjs".into()],
            env: std::collections::BTreeMap::from([(
                "DOUBAO_PAINTER_HOME".to_owned(),
                "D:/tools/dsh-doubao-painter".to_owned(),
            )]),
        }];
    })
    .await;

    let resp = t
        .post(
            "/v1/agents",
            json!({ "name": "painter", "plugin": "codex", "model": "mock-codex", "role": "worker",
                    "cwd": t.home.path().display().to_string() }),
        )
        .await;
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());

    let mut w = t.watch().await;
    t.send("painter", "hi [mcp]").await;
    w.until("turn completed", |e| {
        matches!(e.kind, EventKind::AgentTurnCompleted { .. })
    })
    .await;
    let output = w.output();
    // The hub's own tools keep their URL and token; the extra one carries its own env.
    assert!(output.contains("crossagents:approve:2"), "{output}");
    assert!(output.contains("doubao:approve:1"), "{output}");
    t.hub.shutdown();
}

#[tokio::test]
async fn old_desktop_cache_cannot_replace_the_cli_picker() {
    let t = TestHub::start_with(|config| {
        config.detect_accounts = false;
        config.plugins.insert(
            "codex".into(),
            PluginConfig {
                driver: Some(DriverKind::CODEX_NATIVE),
                native_command: vec![MOCK_AGENT.into(), "app-server".into()],
                ..PluginConfig::default()
            },
        );
    })
    .await;
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("models_cache.json");
    std::fs::write(
        home.path().join("auth.json"),
        r#"{"OPENAI_API_KEY":"mock"}"#,
    )
    .unwrap();
    let cache = |version: &str, id: &str| {
        json!({
            "client_version":version, "fetched_at":chrono::Utc::now(),
            "models":[
                {"slug":id,"visibility":"list","priority":1},
                {"slug":"mock-codex-mini","visibility":"list","priority":2,"context_window":12345,
                 "supported_reasoning_levels":[{"effort":"low"}]}
            ]
        })
        .to_string()
    };
    std::fs::write(&file, cache("0.174.0", "legacy")).unwrap();
    let response = t
        .post(
            "/v1/accounts",
            json!({
                "id":"cx","provider":"codex","home":home.path()
            }),
        )
        .await;
    assert_eq!(response.status(), 201);
    let store = t.hub.bus.store();
    let mut account = store.get_account("cx").await.unwrap();
    account.proxy = Some("direct".into());
    store.update_account(&account).await.unwrap();

    let models = || async {
        t.get("/v1/accounts/cx/models")
            .await
            .json::<Value>()
            .await
            .unwrap()
    };
    let list = models().await;
    assert_eq!(list[0]["id"], "mock-codex", "{list}");
    assert_eq!(list[0]["efforts"], json!(["high", "ultra"]));
    assert_eq!(list[1]["context_window"], 12345);
    assert_eq!(list[1]["efforts"], json!([]));
    assert_eq!(list.as_array().unwrap().len(), 2);

    // Explicit reads must feed the plugin picker immediately, without a second background scan.
    let plugins: Value = t.get("/v1/plugins").await.json().await.unwrap();
    let picker = plugins["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "codex")
        .unwrap();
    assert_eq!(
        picker["all_models"],
        json!(["mock-codex", "mock-codex-mini"])
    );
    assert_eq!(
        picker["efforts_by_model"]["mock-codex"],
        json!(["high", "ultra"])
    );

    std::fs::write(&file, cache("0.174.0", "older")).unwrap();
    assert_eq!(models().await, list);
    std::fs::write(&file, "{").unwrap();
    assert_eq!(models().await, list);

    let agent = t
        .post(
            "/v1/agents",
            json!({
                "name":"test-efforts","plugin":"codex","role":"worker",
                "cwd":t.home.path(),"config":{"account":"cx","effort":"ultra"}
            }),
        )
        .await;
    assert_eq!(agent.status(), 201, "{}", agent.text().await.unwrap());
    let switched: Value = t
        .post(
            "/v1/agents/test-efforts/model",
            json!({
                "model":"mock-codex-mini","effort":"high"
            }),
        )
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(switched["model"], "mock-codex-mini");
    assert!(switched["config"].get("effort").is_none());

    // A current CLI file may legitimately remove or rename models.
    std::fs::write(&file, cache("0.177.3", "replacement")).unwrap();
    assert_eq!(models().await[0]["id"], "replacement");
    t.hub.shutdown();
}
