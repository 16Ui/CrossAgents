//! Integration tests of the local API against a real hub on a random port.

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use crossagents_api_types::{
    Agent, ChangesResponse, CommitGraph, FileContentResponse, FileKind, FileSearchResponse,
    FileStatusResponse, FileTreeResponse, GraphRefKind, ImageContent, ListAgentsResponse,
    ListPluginsResponse, ResolvePathsResponse, Run,
};
use crossagents_hub::{HubConfig, Paths, RunningHub};
use futures::StreamExt;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

struct TestHub {
    hub: RunningHub,
    client: Client,
    base: String,
    paths: Paths,
    _home: tempfile::TempDir,
}

impl TestHub {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    /// A hub whose configuration is adjusted before it starts (a plugin's CLI, say).
    async fn start_with(adjust: impl FnOnce(&mut HubConfig)) -> Self {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::new(home.path());
        let mut config = HubConfig::new(paths.clone(), 0);
        adjust(&mut config);
        let hub = crossagents_hub::start(config).await.unwrap();
        let base = format!("http://{}", hub.addr);
        Self {
            hub,
            client: Client::new(),
            base,
            paths,
            _home: home,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    fn get(&self, path: &str) -> reqwest::RequestBuilder {
        self.client.get(self.url(path)).bearer_auth(&self.hub.token)
    }

    fn image(&self, path: &Path) -> reqwest::RequestBuilder {
        let mut url = reqwest::Url::parse(&self.url("/v1/agents/painter/files/image")).unwrap();
        url.query_pairs_mut()
            .append_pair("path", &path.to_string_lossy());
        self.client.get(url).bearer_auth(&self.hub.token)
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(self.url(path))
            .bearer_auth(&self.hub.token)
    }

    fn delete(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .delete(self.url(path))
            .bearer_auth(&self.hub.token)
    }

    async fn create(&self, name: &str) -> reqwest::Response {
        let cwd = self._home.path().display().to_string();
        self.post("/v1/agents")
            .json(&json!({ "name": name, "plugin": "claude", "model": "haiku", "role": "worker", "cwd": cwd }))
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_started_hub_puts_this_executable_in_the_shims_directory() {
    let t = TestHub::start().await;
    // `cargo` in a run worktree is the hub's executable (docs/tasks/LOCKS.md §4.6).
    let dir = crossagents_hub::shims::dir(&t.paths);
    let shim = crossagents_hub::shims::file(&dir, "cargo");
    assert!(shim.is_file(), "{}", shim.display());
    let exe = std::env::current_exe().unwrap();
    assert_eq!(
        std::fs::metadata(&shim).unwrap().len(),
        std::fs::metadata(&exe).unwrap().len(),
        "{} is not this executable",
        shim.display()
    );
}

#[tokio::test]
async fn health_is_public_and_everything_else_needs_the_token() {
    let t = TestHub::start().await;
    let health: Value = t
        .client
        .get(t.url("/v1/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], "ok");

    let anon = t.client.get(t.url("/v1/agents")).send().await.unwrap();
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    let body: Value = anon.json().await.unwrap();
    assert_eq!(body["error"]["code"], "unauthorized");

    let wrong = t
        .client
        .get(t.url("/v1/agents"))
        .bearer_auth("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    assert_eq!(
        t.get("/v1/info").send().await.unwrap().status(),
        StatusCode::OK
    );
}

#[tokio::test]
async fn qoder_cn_login_uses_the_local_admin_api_and_hides_cli_output() {
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("qodercn.mjs");
    std::fs::write(
        &cli,
        r#"
const args = process.argv.slice(2);
if (args[0] === "--version") console.log("1.1.103");
else if (args[0] === "status") console.log(JSON.stringify({logged_in: false}));
else if (args[0] === "login") console.log("https://other.example/?mock-private-challenge");
"#,
    )
    .unwrap();
    let t = TestHub::start_with(|config| {
        config.detect_accounts = false;
        config.plugins.insert(
            "qoder-cn".into(),
            crossagents_plugins::PluginConfig {
                native_command: vec!["node".into(), cli.display().to_string()],
                ..Default::default()
            },
        );
    })
    .await;
    let plugin_list: ListPluginsResponse = t
        .get("/v1/plugins")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(plugin_list.plugins.iter().any(|p| p.name == "qoder"));
    let cn = plugin_list
        .plugins
        .iter()
        .find(|p| p.name == "qoder-cn")
        .unwrap();
    assert_eq!(cn.driver, crossagents_core::DriverKind::ACP_GENERIC);
    assert!(!cn.capabilities.rate_limits);
    assert!(cn.cli.as_ref().unwrap().installed);
    let nodes: crossagents_api_types::ListNodesResponse = t
        .get("/v1/nodes")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let local = nodes.nodes.iter().find(|node| node.local).unwrap();
    assert!(
        local
            .plugins
            .iter()
            .any(|p| p.name == "qoder-cn" && p.installed)
    );
    assert!(local.plugins.iter().any(|p| p.name == "qoder"));
    let relative_home = format!("qoder-cn-relative-{}", crossagents_core::AgentId::new());
    let relative = t
        .post("/v1/accounts")
        .json(&json!({
            "provider": "qoder-cn", "id": "cn-relative", "home": relative_home
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(relative.status(), StatusCode::CONFLICT);
    let error: Value = relative.json().await.unwrap();
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("Qoder CN account home must be an absolute path")
    );
    assert!(!Path::new(&relative_home).exists());
    assert_eq!(
        t.get("/v1/accounts/cn-relative/status")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let created = t
        .post("/v1/accounts")
        .json(&json!({ "provider": "qoder-cn", "id": "cn-test" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let endpoint = "/v1/accounts/cn-test/login";
    let started: crossagents_api_types::LoginStarted = t
        .post(endpoint)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started.local_browser, Some(true));
    assert_eq!(started.url, None);
    assert_eq!(
        t.delete(endpoint).send().await.unwrap().status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        t.client
            .delete(t.url(endpoint))
            .bearer_auth(&t.hub.read_token)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    t.hub.shutdown();
    t.hub.wait().await.unwrap();
}

#[tokio::test]
async fn a_pasted_token_goes_to_the_account_directory_and_never_comes_back() {
    let t = TestHub::start().await;
    let created = t
        .post("/v1/accounts")
        .json(&json!({ "provider": "qoder-cn", "id": "cn-token" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let account: Value = created.json().await.unwrap();
    let home = Path::new(account["home"].as_str().unwrap()).to_path_buf();

    let saved = t
        .post("/v1/accounts/cn-token/token")
        .json(&json!({ "token": "pt-secret" }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), StatusCode::OK);
    let echoed: Value = saved.json().await.unwrap();
    assert!(!echoed.to_string().contains("pt-secret"));
    assert_eq!(
        std::fs::read_to_string(home.join(".crossagents-pat")).unwrap(),
        "pt-secret"
    );

    let cleared = t
        .post("/v1/accounts/cn-token/token")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    assert!(!home.join(".crossagents-pat").exists());

    assert_eq!(
        t.post("/v1/accounts/missing/token")
            .json(&json!({ "token": "pt-secret" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    t.hub.shutdown();
}

#[tokio::test]
async fn qoder_worktree_config_cannot_open_or_resume_against_cn_accounts() {
    use crossagents_drivers::qoder_native::{self, QoderRegion};

    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("qodercli.mjs");
    let launched = dir.path().join("launched.jsonl");
    std::fs::write(
        &cli,
        r#"
import fs from "node:fs";
import readline from "node:readline";
const args = process.argv.slice(2);
if (args[0] === "--version") {
  console.log("1.1.103");
} else if (args.includes("--output-format")) {
  fs.appendFileSync(new URL("./launched.jsonl", import.meta.url),
    JSON.stringify({home: process.env.QODER_CONFIG_DIR, resume: args.includes("--resume")}) + "\n");
  for await (const line of readline.createInterface({input: process.stdin})) {
    const frame = JSON.parse(line);
    if (frame.type === "control_request") {
      console.log(JSON.stringify({type: "control_response",
        response: {subtype: "success", request_id: frame.request_id, response: {}}}));
    }
  }
}
"#,
    )
    .unwrap();
    let t = TestHub::start_with(|config| {
        config.detect_accounts = false;
        config.plugins.insert(
            "qoder".into(),
            crossagents_plugins::PluginConfig {
                native_command: vec!["node".into(), cli.display().to_string()],
                ..Default::default()
            },
        );
    })
    .await;
    let cn_account = dir.path().join("cn-account");
    t.post("/v1/accounts")
        .json(&json!({"provider": "qoder-cn", "id": "registered-cn", "home": cn_account}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    // Register the international default without writing into the machine's actual home.
    t.hub
        .bus
        .store()
        .insert_account(&crossagents_core::Account {
            id: "intl-default".into(),
            provider: "qoder".into(),
            label: "Qoder".into(),
            home: qoder_native::default_home_for(QoderRegion::International).unwrap(),
            created_at: chrono::Utc::now(),
            codebuddy_site: None,
            egress: None,
            proxy: None,
        })
        .await
        .unwrap();
    let cn_default = qoder_native::default_home_for(QoderRegion::China).unwrap();
    let mut expected_launches = Vec::new();
    for (name, account) in [
        ("intl-unbound", None),
        ("intl-default-bound", Some("intl-default")),
    ] {
        let cwd = t.paths.home.join("worktrees").join("qoder-run").join(name);
        std::fs::create_dir_all(&cwd).unwrap();
        let set_config = |home: &Path| {
            std::fs::write(
                cwd.join("crossagents.toml"),
                format!("[run.env]\nQODER_CONFIG_DIR = {}\n", json!(home)),
            )
            .unwrap();
        };
        let agent: Agent = t
            .post("/v1/agents")
            .json(&json!({"name": name, "plugin": "qoder", "cwd": cwd,
                "config": {"account": account, "proxy": "direct"}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let start = format!("/v1/agents/{}/start", agent.id);
        let stop = format!("/v1/agents/{}/stop", agent.id);
        for resume in [false, true] {
            let before = std::fs::read(&launched).unwrap_or_default();
            for home in [&cn_default, &cn_account] {
                set_config(home);
                let rejected = t.post(&start).send().await.unwrap();
                assert_eq!(rejected.status(), StatusCode::CONFLICT);
                let error: Value = rejected.json().await.unwrap();
                assert!(
                    error["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("belongs to the other Qoder region")
                );
                assert_eq!(std::fs::read(&launched).unwrap_or_default(), before);
            }

            let relative = Path::new("intl-config");
            let intl_home = agent.cwd.join(relative);
            std::fs::create_dir_all(&intl_home).unwrap();
            set_config(relative);
            t.post(&start)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            t.post(&stop)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            expected_launches.push(json!({"home": intl_home, "resume": resume}));
            let observed: Vec<Value> = std::fs::read_to_string(&launched)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(observed, expected_launches);
            assert!(
                t.hub
                    .bus
                    .store()
                    .last_session_id(agent.id)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
    }
    t.hub.shutdown();
    t.hub.wait().await.unwrap();
}

const QODER_ACP_MOCK: &str = r#"
import fs from "node:fs";
import readline from "node:readline";
const args = process.argv.slice(2);
const config = JSON.stringify(process.env.QODER_CONFIG_DIR);
if (args.includes("--version")) {
  console.log("1.1.103");
} else if (args.includes("--resume")) {
  console.log(config);
} else if (args.includes("--acp")) {
  fs.appendFileSync(new URL("./acp.jsonl", import.meta.url), config + "\n");
  for await (const line of readline.createInterface({input: process.stdin})) {
    const { id, method } = JSON.parse(line);
    if (id == null) continue;
    const result = method === "initialize" ? {protocolVersion: 1}
      : method === "session/new" ? {sessionId: "mock-acp-session"} : {};
    console.log(JSON.stringify({jsonrpc: "2.0", id, result}));
  }
} else if (args.includes("--output-format")) {
  fs.appendFileSync(new URL("./acp.jsonl", import.meta.url),
    JSON.stringify(process.env.QODERCN_CONFIG_DIR ?? process.env.QODER_CONFIG_DIR) + "\n");
  for await (const line of readline.createInterface({input: process.stdin})) {
    const frame = JSON.parse(line);
    if (frame.type === "control_request") {
      console.log(JSON.stringify({type: "control_response",
        response: {subtype: "success", request_id: frame.request_id, response: {}}}));
    }
  }
}
"#;

#[tokio::test]
async fn qoder_default_config_overrides_inherited_cn_config_for_acp_and_terminal() {
    use crossagents_drivers::qoder_native::{self, QoderRegion};

    const CHILD: &str = "CROSSAGENTS_TEST_QODER_INHERITED_CONFIG";
    const TEST: &str = "qoder_default_config_overrides_inherited_cn_config_for_acp_and_terminal";
    let cn_default = qoder_native::default_home_for(QoderRegion::China).unwrap();
    let Some(cn_account) = std::env::var_os(CHILD).map(std::path::PathBuf::from) else {
        // Each child starts its own Hub with a conflicting inherited variable. Other
        // tests in this binary keep their original environment.
        let dir = tempfile::tempdir().unwrap();
        let cn_account = dir.path().join("registered-cn");
        for inherited in [&cn_default, &cn_account] {
            let output = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST])
                .env(CHILD, &cn_account)
                .env("QODER_CONFIG_DIR", inherited)
                .output()
                .await
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        }
        return;
    };

    let intl_home = qoder_native::default_home_for(QoderRegion::International).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cli = dir.path().join("qodercli.mjs");
    let acp_log = dir.path().join("acp.jsonl");
    std::fs::write(&cli, QODER_ACP_MOCK).unwrap();
    let t = TestHub::start_with(|config| {
        config.detect_accounts = false;
        let command = vec!["node".into(), cli.display().to_string()];
        let mut acp = command.clone();
        acp.push("--acp".into());
        config.plugins.insert(
            "qoder".into(),
            crossagents_plugins::PluginConfig {
                command: acp,
                native_command: command,
                ..Default::default()
            },
        );
    })
    .await;
    for (id, provider, home) in [
        ("intl-default", "qoder", &intl_home),
        ("registered-cn", "qoder-cn", &cn_account),
    ] {
        t.hub
            .bus
            .store()
            .insert_account(&crossagents_core::Account {
                id: id.into(),
                provider: provider.into(),
                home: home.clone(),
                label: id.into(),
                created_at: chrono::Utc::now(),
                codebuddy_site: None,
                egress: None,
                proxy: None,
            })
            .await
            .unwrap();
    }
    let mut expected_launches = 0;
    for (name, account) in [("unbound", None), ("bound", Some("intl-default"))] {
        for driver in ["qoder-native", "acp-generic"] {
            let agent: Agent = t
                .post("/v1/agents")
                .json(
                    &json!({"name": format!("{name}-{driver}"), "plugin": "qoder",
                    "driver": driver, "cwd": dir.path(),
                    "config": {"account": account, "proxy": "direct"}}),
                )
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let endpoint = format!("/v1/agents/{}", agent.id);
            if driver == "acp-generic" {
                t.post(&format!("{endpoint}/start"))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap();
                t.post(&format!("{endpoint}/stop"))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap();
                expected_launches += 1;
                let observed: Vec<Value> = std::fs::read_to_string(&acp_log)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(observed, vec![json!(intl_home); expected_launches]);
                continue;
            }
            t.hub
                .bus
                .publish(crossagents_core::EventKind::AgentSessionStarted {
                    id: agent.id,
                    session_id: "2abfb099-389d-4730-bdc5-b01429cae09e".into(),
                })
                .await
                .unwrap();
            let resume: crossagents_api_types::ResumeCommandResponse = t
                .get(&format!("{endpoint}/resume-command"))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            let mut shell = if cfg!(windows) {
                let mut shell = tokio::process::Command::new("powershell.exe");
                shell.args(["-NoProfile", "-NonInteractive", "-Command"]);
                shell
            } else {
                let mut shell = tokio::process::Command::new("sh");
                shell.arg("-c");
                shell
            };
            let output = shell.arg(resume.command.unwrap()).output().await.unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                json!(intl_home)
            );
        }
    }
    t.hub.shutdown();
    t.hub.wait().await.unwrap();
}

#[tokio::test]
async fn qoder_acp_validates_the_effective_cli_region_before_launch() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("acp.mjs");
    let acp_log = dir.path().join("acp.jsonl");
    std::fs::write(&script, QODER_ACP_MOCK).unwrap();
    #[cfg(windows)]
    let node = crossagents_drivers::process::resolve_program("node");
    let make_command = |name: &str| {
        let program = dir
            .path()
            .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        #[cfg(windows)]
        if std::fs::hard_link(&node, &program).is_err() {
            std::fs::copy(&node, &program).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(&program, "#!/bin/sh\nexec node \"$@\"\n").unwrap();
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let output = std::process::Command::new(&program)
            .arg(&script)
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1.1.103");
        vec![
            program.display().to_string(),
            script.display().to_string(),
            "--acp".into(),
        ]
    };
    let script_command = |name: &str| {
        let file = dir.path().join(name);
        std::fs::write(&file, "void import('./acp.mjs');").unwrap();
        vec!["node".into(), file.display().to_string()]
    };
    let npm_shim = |name: &str| {
        let file = dir.path().join(if cfg!(windows) {
            format!("{name}.cmd")
        } else {
            name.into()
        });
        #[cfg(windows)]
        std::fs::write(&file, "@node \"%~dp0acp.mjs\" %*\r\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(
                &file,
                "#!/bin/sh\nexec node \"$(dirname \"$0\")/acp.mjs\" \"$@\"\n",
            )
            .unwrap();
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let output = std::process::Command::new(&file)
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success(), "{name}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "1.1.103");
        file.display().to_string()
    };
    let append = |mut command: Vec<String>, args: &[&str]| {
        command.extend(args.iter().map(|arg| (*arg).to_owned()));
        command
    };
    let cn = make_command("qodercn");
    let intl = make_command("qodercli");
    let intl_alias = make_command("qoder");
    let npx = npm_shim("npx");
    let npm = npm_shim("npm");
    let cn_dispatch = script_command("qodercn-npm-dispatcher.cjs");
    let intl_dispatch = script_command("qoder-npm-dispatcher.cjs");
    let cn_npm = vec![
        npx.clone(),
        "-y".into(),
        "@qodercn-ai/qoderclicn@1.1.103".into(),
    ];
    let intl_npm = vec![
        npm.clone(),
        "exec".into(),
        "--yes".into(),
        "--".into(),
        "@qoder-ai/qodercli@1.1.103".into(),
    ];
    let cn_acp_commands = [
        cn.clone(),
        make_command("qoderclicn"),
        append(cn_dispatch.clone(), &["--acp"]),
        append(cn_npm.clone(), &["--acp"]),
        append(
            vec![npm],
            &[
                "x",
                "--package",
                "@qodercn-ai/qoderclicn",
                "--",
                "qodercn",
                "--acp",
            ],
        ),
    ];
    let intl_acp_commands = [
        intl.clone(),
        append(intl_dispatch.clone(), &["--acp"]),
        append(intl_npm.clone(), &["--acp"]),
    ];
    let intl_home = crossagents_drivers::qoder_native::default_home().unwrap();
    let cn_home = crossagents_drivers::qoder_native::default_home_for(
        crossagents_drivers::qoder_native::QoderRegion::China,
    )
    .unwrap();

    let run = async |hub: &TestHub,
                     name: &str,
                     plugin: &str,
                     command: Option<&Vec<String>>,
                     expected_home: Option<&Path>| {
        let before = std::fs::read_to_string(&acp_log).unwrap_or_default();
        let driver = if plugin == "qoder" {
            "acp-generic"
        } else {
            "qoder-native"
        };
        let agent: Agent = hub
            .post("/v1/agents")
            .json(&json!({"name": name, "plugin": plugin, "driver": driver,
                "cwd": dir.path(), "config": {"command": command, "proxy": "direct"}}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let start = format!("/v1/agents/{}/start", agent.id);
        let response = hub.post(&start).send().await.unwrap();
        if let Some(home) = expected_home {
            let status = response.status();
            assert!(
                status.is_success(),
                "{name}: {status} {}",
                response.text().await.unwrap()
            );
            hub.post(&format!("/v1/agents/{}/stop", agent.id))
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap();
            let after = std::fs::read_to_string(&acp_log).unwrap();
            let new_lines = after.strip_prefix(&before).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(new_lines).unwrap(),
                json!(home)
            );
        } else {
            assert_eq!(response.status(), StatusCode::CONFLICT, "{name}");
            let error: Value = response.json().await.unwrap();
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("Qoder CLI executable belongs to the other region"),
                "{name}: {error}"
            );
            assert_eq!(
                std::fs::read_to_string(&acp_log).unwrap_or_default(),
                before,
                "{name}"
            );
        }
    };
    let configure = |config: &mut HubConfig, acp: &Vec<String>| {
        config.detect_accounts = false;
        config.plugins.insert(
            "qoder".into(),
            crossagents_plugins::PluginConfig {
                command: acp.clone(),
                native_command: intl_dispatch.clone(),
                ..Default::default()
            },
        );
        config.plugins.insert(
            "qoder-cn".into(),
            crossagents_plugins::PluginConfig {
                native_command: cn_dispatch.clone(),
                ..Default::default()
            },
        );
    };
    for command in &cn_acp_commands {
        let hub = TestHub::start_with(|config| configure(config, command)).await;
        run(&hub, "cn-default", "qoder", None, None).await;
        run(
            &hub,
            "intl-override",
            "qoder",
            Some(&intl),
            Some(&intl_home),
        )
        .await;
        hub.hub.shutdown();
        hub.hub.wait().await.unwrap();
    }

    let hub = TestHub::start_with(|config| {
        configure(config, &intl);
        // A native plugin default must pass the same guard as an agent override.
        config.plugins.get_mut("qoder-cn").unwrap().native_command = intl_dispatch.clone();
    })
    .await;
    run(&hub, "intl-default", "qoder", None, Some(&intl_home)).await;
    for (index, command) in cn_acp_commands.iter().enumerate() {
        run(
            &hub,
            &format!("cn-override-{index}"),
            "qoder",
            Some(command),
            None,
        )
        .await;
    }
    for (index, command) in intl_acp_commands.iter().enumerate() {
        run(
            &hub,
            &format!("intl-override-{index}"),
            "qoder",
            Some(command),
            Some(&intl_home),
        )
        .await;
    }
    for (index, command) in [&intl_alias, &intl_dispatch, &intl_npm]
        .into_iter()
        .enumerate()
    {
        run(
            &hub,
            &format!("intl-in-cn-{index}"),
            "qoder-cn",
            Some(command),
            None,
        )
        .await;
    }
    run(&hub, "intl-native-default-in-cn", "qoder-cn", None, None).await;
    run(
        &hub,
        "cn-native",
        "qoder-cn",
        Some(&cn_dispatch),
        Some(&cn_home),
    )
    .await;
    run(&hub, "cn-npm", "qoder-cn", Some(&cn_npm), Some(&cn_home)).await;
    hub.hub.shutdown();
    hub.hub.wait().await.unwrap();
}

#[tokio::test]
async fn qoder_cn_terminal_resume_uses_the_agent_command_and_checks_its_region() {
    let dir = tempfile::tempdir().unwrap();
    let default_cli = dir.path().join("qodercn.mjs");
    let override_cli = dir.path().join("qoderclicn.mjs");
    std::fs::write(&default_cli, "console.log('1.1.103');").unwrap();
    std::fs::write(
        &override_cli,
        r#"
import assert from "node:assert/strict";
assert.equal(process.argv[2], "--resume");
assert(!Object.hasOwn(process.env, "QODERCN_SERVICE_ACCOUNT_KEY"));
console.log("resumed-by-agent-cli");
"#,
    )
    .unwrap();
    let t = TestHub::start_with(|config| {
        config.detect_accounts = false;
        config.plugins.insert(
            "qoder-cn".into(),
            crossagents_plugins::PluginConfig {
                native_command: vec!["node".into(), default_cli.display().to_string()],
                ..Default::default()
            },
        );
    })
    .await;
    let session_id = "2abfb099-389d-4730-bdc5-b01429cae09e";
    for (name, cli) in [
        ("cn-override", override_cli),
        ("cn-wrong-region", dir.path().join("qodercli.mjs")),
    ] {
        let agent: Agent = t
            .post("/v1/agents")
            .json(&json!({
                "name": name, "plugin": "qoder-cn", "driver": "qoder-native", "role": "worker", "cwd": dir.path(),
                "config": { "command": ["node", cli] }
            }))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        t.hub
            .bus
            .publish(crossagents_core::EventKind::AgentSessionStarted {
                id: agent.id,
                session_id: session_id.into(),
            })
            .await
            .unwrap();
        let resume: crossagents_api_types::ResumeCommandResponse = t
            .get(&format!("/v1/agents/{}/resume-command", agent.id))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        if name == "cn-override" {
            let command = resume.command.unwrap();
            assert!(command.contains("qoderclicn.mjs"));
            assert!(!command.contains("qodercn.mjs"));
            assert!(command.contains("--resume") && command.contains(session_id));
            let mut shell = if cfg!(windows) {
                let mut shell = tokio::process::Command::new("powershell.exe");
                shell.args(["-NoProfile", "-NonInteractive", "-Command"]);
                shell
            } else {
                let mut shell = tokio::process::Command::new("sh");
                shell.arg("-c");
                shell
            };
            let output = shell
                .arg(command)
                .env("QODERCN_SERVICE_ACCOUNT_KEY", "mock-legacy-key")
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "resumed-by-agent-cli"
            );
        } else {
            assert!(resume.command.is_none());
            assert!(resume.unavailable.is_some());
        }
    }
    t.hub.shutdown();
    t.hub.wait().await.unwrap();
}

#[tokio::test]
async fn create_agent_cursor_permission() {
    let t = TestHub::start().await;
    let cwd = t._home.path().display().to_string();
    for (name, plugin, permission) in [
        ("cursor-guard", "cursor", "guard"),
        ("cursor-bypass", "cursor", "bypass"),
        ("claude-guard", "claude", "guard"),
    ] {
        let response = t
            .post("/v1/agents")
            .json(&json!({
                "name": name, "plugin": plugin, "role": "worker", "cwd": cwd,
                "config": { "permission": permission }
            }))
            .send()
            .await
            .unwrap();
        if cfg!(windows) && plugin == "cursor" && permission == "guard" {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: Value = response.json().await.unwrap();
            let expected = crossagents_plugins::builtin::config("cursor")
                .and_then(|c| c.bypass_only_reason_for(crossagents_core::DeviceOs::Windows))
                .expect("cursor defines a Windows bypass-only reason");
            assert_eq!(body["error"]["message"], expected);
        } else {
            assert_eq!(response.status(), StatusCode::CREATED);
            let agent: Agent = response.json().await.unwrap();
            assert_eq!(agent.config["permission"], permission);
        }
    }
    let agents: ListAgentsResponse = t
        .get("/v1/agents")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agents.agents.len(), if cfg!(windows) { 2 } else { 3 });
}

#[tokio::test]
async fn agent_lifecycle() {
    let t = TestHub::start().await;
    let created = t.create("alice").await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let alice: Agent = created.json().await.unwrap();
    assert_eq!(alice.name, "alice");

    // A name a person typed is theirs: taken (ignoring case) is a conflict, not "alice 2".
    assert_eq!(t.create("alice").await.status(), StatusCode::CONFLICT);
    assert_eq!(t.create("Alice").await.status(), StatusCode::CONFLICT);
    assert_eq!(t.create("Bad/Name").await.status(), StatusCode::BAD_REQUEST);

    let list: ListAgentsResponse = t
        .get("/v1/agents")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list.agents, vec![alice.clone()]);

    let by_name: Agent = t
        .get("/v1/agents/alice")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let by_id: Agent = t
        .get(&format!("/v1/agents/{}", alice.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(by_name, alice);
    assert_eq!(by_id, alice);

    let deleted = t.delete("/v1/agents/alice").send().await.unwrap();
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let missing = t.get("/v1/agents/alice").send().await.unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn names_are_for_people() {
    let t = TestHub::start().await;
    assert_eq!(t.create("alice").await.status(), StatusCode::CREATED);
    // Names are for people: spaces and any script are fine; the address is the id.
    assert_eq!(t.create("Nova 2").await.status(), StatusCode::CREATED);
    // No name: the hub makes one up, and says so.
    let made: Value = t
        .post("/v1/agents")
        .json(&json!({ "plugin": "claude", "role": "worker", "cwd": "" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(made["name_source"], "generated", "{made}");
    assert!(
        !crossagents_core::names::is_vendor_word(made["name"].as_str().unwrap(), &[]),
        "{made}"
    );
}

#[tokio::test]
async fn bad_cwd_is_rejected() {
    let t = TestHub::start().await;
    let resp = t
        .post("/v1/agents")
        .json(&json!({ "name": "a", "plugin": "claude", "role": "worker", "cwd": "/definitely/not/here" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_agent_without_cwd_gets_a_chat_directory() {
    let t = TestHub::start().await;
    let resp = t
        .post("/v1/agents")
        .json(&json!({ "name": "Kai", "topic": "写个冒泡排序", "plugin": "claude", "role": "worker", "cwd": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let agent: Value = resp.json().await.unwrap();
    let cwd = std::path::PathBuf::from(agent["cwd"].as_str().unwrap());
    assert!(cwd.is_dir());
    // By id: the name can change.
    let id = agent["id"].as_str().unwrap();
    assert!(cwd.ends_with(format!("chats/{id}")), "{}", cwd.display());
    assert_eq!(agent["topic"], "写个冒泡排序");
}

/// The gallery reaches sessions that exist and sessions to come; text avatars and a person's own
/// choice stay, and a removed picture leaves no session pointing at it.
#[tokio::test]
async fn the_avatar_gallery_gives_every_session_a_stable_picture() {
    use base64::Engine as _;
    let picture =
        |n: u8| base64::engine::general_purpose::STANDARD.encode([0x89, b'P', b'N', b'G', n]);
    let t = TestHub::start().await;
    let agent = |t: &TestHub, name: &str| {
        let request = t.get(&format!("/v1/agents/{name}"));
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };

    // An empty gallery changes nothing.
    assert_eq!(t.create("old").await.status(), StatusCode::CREATED);
    assert!(agent(&t, "old").await["profile"]["avatar_image"].is_null());
    let cwd = t._home.path().display().to_string();
    let emoji = t
        .post("/v1/agents")
        .json(&json!({ "name": "emoji", "plugin": "claude", "role": "worker", "cwd": cwd, "profile": { "avatar": "🎨" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(emoji.status(), StatusCode::CREATED);

    // An upload reaches the existing session, and only it.
    let done: Value = t
        .post("/v1/avatars")
        .json(&json!({ "images": [picture(1), picture(2)] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(done["added"].as_array().unwrap().len(), 2);
    assert_eq!(done["assigned"], 1);
    let old = agent(&t, "old").await["profile"]["avatar_image"].clone();
    assert!(old.is_string());
    assert!(agent(&t, "emoji").await["profile"]["avatar_image"].is_null());

    // A new session takes the least used picture, and another upload moves nobody.
    assert_eq!(t.create("new").await.status(), StatusCode::CREATED);
    let new = agent(&t, "new").await["profile"]["avatar_image"].clone();
    assert!(new.is_string());
    assert_ne!(old, new);
    let again: Value = t
        .post("/v1/avatars")
        .json(&json!({ "images": [picture(1), picture(3)] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["added"].as_array().unwrap().len(), 1);
    assert_eq!(again["assigned"], 0);
    assert_eq!(agent(&t, "old").await["profile"]["avatar_image"], old);

    // The picture reads back; other types are refused by their bytes.
    let id = old.as_str().unwrap();
    let read: Value = t
        .get(&format!("/v1/avatars/{id}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(read["mime"], "image/png");
    let svg = base64::engine::general_purpose::STANDARD.encode("<svg/>");
    let refused = t
        .post("/v1/avatars")
        .json(&json!({ "images": [svg] }))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);

    // Removing it returns its session to a letter.
    let removed = t.delete(&format!("/v1/avatars/{id}")).send().await.unwrap();
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    assert!(agent(&t, "old").await["profile"]["avatar_image"].is_null());
    let gallery: Value = t
        .get("/v1/avatars")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(gallery["avatars"].as_array().unwrap().len(), 2);
    let gone = t.get(&format!("/v1/avatars/{id}")).send().await.unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

/// The commands an agent's CLI brings are unknown until a session reports them.
#[tokio::test]
async fn commands_are_unknown_until_a_session_reports_them() {
    let t = TestHub::start().await;
    assert_eq!(t.create("quiet").await.status(), StatusCode::CREATED);

    let body: Value = t
        .get("/v1/agents/quiet/commands")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["known"], false);
    assert_eq!(body["commands"], json!([]));
    assert!(
        body["note"].as_str().unwrap().contains("还没启动过会话"),
        "{body}"
    );

    assert_eq!(
        t.get("/v1/agents/nobody/commands")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn plugin_manifest_commands_and_workspace_skills_are_returned_before_start() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join(".agents").join("skills").join("ship-it");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: ship-it\ndescription: Ship release cleanly\n---\n",
    )
    .unwrap();

    let t = TestHub::start_with(|cfg| {
        cfg.plugins.insert(
            "custom-cli".into(),
            crossagents_plugins::PluginConfig {
                command: vec!["mock".into()],
                models: vec!["m1".into()],
                commands: crossagents_plugins::PluginCommandsConfig {
                    builtin: vec![crossagents_core::AgentCommand {
                        name: "plan".into(),
                        description: Some("Plan before coding".into()),
                        kind: crossagents_core::AgentCommandKind::Command,
                    }],
                    skill_dirs: vec![".agents/skills".into()],
                    command_dirs: vec![],
                },
                ..Default::default()
            },
        );
    })
    .await;
    let create = t
        .post("/v1/agents")
        .json(&json!({
            "name": "planner",
            "plugin": "custom-cli",
            "role": "worker",
            "cwd": dir.path(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), StatusCode::CREATED);

    let body: Value = t
        .get("/v1/agents/planner/commands")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["known"], true, "{body}");
    assert!(body.get("note").is_none(), "{body}");
    let listed: Vec<(&str, &str)> = body["commands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].as_str().unwrap(), c["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(listed, [("plan", "command"), ("ship-it", "skill")]);
}

#[tokio::test]
async fn model_and_effort_are_set_together_and_effort_can_be_cleared() {
    let t = TestHub::start().await;
    assert_eq!(t.create("a").await.status(), StatusCode::CREATED);
    let set = |body: Value| t.post("/v1/agents/a/model").json(&body).send();

    let agent: Value = set(json!({ "model": "opus", "effort": "high" }))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agent["model"], "opus");
    assert_eq!(agent["config"]["effort"], "high");

    // No effort: the model changes, the effort stays.
    let agent: Value = set(json!({ "model": "sonnet" }))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(agent["model"], "sonnet");
    assert_eq!(agent["config"]["effort"], "high");

    // Empty effort: back to the model's default, also after a reload.
    set(json!({ "model": "sonnet", "effort": "" }))
        .await
        .unwrap();
    let agent: Value = t
        .get("/v1/agents/a")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        agent["config"].get("effort").is_none(),
        "{}",
        agent["config"]
    );
}

/// Reads SSE `data:` payloads until `n` events have arrived.
async fn read_events(resp: reqwest::Response, n: usize) -> Vec<Value> {
    let mut stream = resp.bytes_stream();
    let mut buf = String::new();
    let mut events = Vec::new();
    while events.len() < n {
        let chunk = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("timed out waiting for events")
            .expect("stream ended")
            .unwrap();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(end) = buf.find("\n\n") {
            let block: String = buf.drain(..end + 2).collect();
            for line in block.lines() {
                if let Some(data) = line.strip_prefix("data: ").or(line.strip_prefix("data:")) {
                    events.push(serde_json::from_str(data).unwrap());
                }
            }
        }
    }
    events
}

#[tokio::test]
async fn events_replay_history_then_follow_live() {
    let t = TestHub::start().await;
    t.create("alice").await;

    let resp = t.get("/v1/events?since=0").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let reader = tokio::spawn(read_events(resp, 3));

    // Give the stream time to replay history before producing a live event.
    tokio::time::sleep(Duration::from_millis(100)).await;
    t.delete("/v1/agents/alice").send().await.unwrap();

    let events = reader.await.unwrap();
    let types: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["hub.started", "agent.created", "agent.removed"]);
    let seqs: Vec<_> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]));

    // Resuming after the first event skips it.
    let resumed = t
        .get("/v1/events")
        .header("Last-Event-ID", seqs[0].to_string())
        .send()
        .await
        .unwrap();
    let again = read_events(resumed, 2).await;
    assert_eq!(again[0]["seq"].as_u64().unwrap(), seqs[1]);
}

#[tokio::test]
async fn second_hub_on_same_home_fails() {
    let t = TestHub::start().await;
    let second = crossagents_hub::start(HubConfig::new(t.paths.clone(), 0)).await;
    let err = second.err().expect("second hub must not start");
    assert!(err.to_string().contains("already running"), "{err}");
}

#[tokio::test]
async fn shutdown_over_api_stops_hub_and_removes_hub_file() {
    let t = TestHub::start().await;
    assert!(t.paths.hub_file().exists());
    // An open event stream must not block shutdown.
    let _stream = t.get("/v1/events").send().await.unwrap();

    let resp = t.post("/v1/shutdown").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(Duration::from_secs(5), t.hub.wait())
        .await
        .expect("hub did not stop")
        .unwrap();
    assert!(!t.paths.hub_file().exists());
}

/// `GET /v1/usage/series` (crates/hub/src/usage_series.rs) refuses what it cannot parse,
/// before reading any log.
#[tokio::test]
async fn usage_series_checks_its_parameters() {
    let t = TestHub::start().await;
    let resp = t.get("/v1/usage/series?range=1y").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("7d, 30d, 90d or all")
    );
    let resp = t.get("/v1/usage/series?group=week").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = t.get("/v1/usage/series?source=nope").send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// docs/API-AUTH.md §3, docs/tasks/DOGFOOD.md §7: a valid credential below the route's level
/// gets 403 naming the level it lacks; an invalid one still 401.
#[tokio::test]
async fn credentials_have_levels() {
    let t = TestHub::start().await;
    let read = &t.hub.read_token;
    assert_eq!(
        std::fs::read_to_string(t.paths.token_read())
            .unwrap()
            .trim(),
        read
    );
    let as_read = |method: reqwest::Method, path: &str| {
        t.client.request(method, t.url(path)).bearer_auth(read)
    };
    assert_eq!(
        as_read(reqwest::Method::GET, "/v1/agents")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let resp = as_read(reqwest::Method::POST, "/v1/runs")
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"]["code"], "forbidden");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("needs write")
    );
    let resp = as_read(reqwest::Method::POST, "/v1/shutdown")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("needs admin")
    );

    // An agent's session token reaches /v1/me only.
    let cwd = t.paths.home.display().to_string();
    let resp = t
        .post("/v1/agents")
        .json(&json!({ "name": "outside", "plugin": "external", "role": "worker", "cwd": cwd }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 201, "{}", resp.text().await.unwrap());
    let info: Value = t
        .post("/v1/agents/outside/connect")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let session = info["token"].as_str().unwrap();
    let as_agent = |path: &str| t.client.get(t.url(path)).bearer_auth(session).send();
    assert_eq!(as_agent("/v1/me").await.unwrap().status(), 200);
    assert_eq!(
        as_agent("/v1/agents").await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    let resp = t
        .client
        .get(t.url("/v1/agents"))
        .bearer_auth(format!("ca-agent-{}", "0".repeat(64)))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "unknown tokens are not valid"
    );

    // The full token still does everything.
    assert_eq!(t.get("/v1/agents").send().await.unwrap().status(), 200);
}

/// What each driver takes as files is part of the agent's transcript, and a kind it does
/// not take is refused before the agent is started (docs/TODO.md §7).
#[tokio::test]
async fn drivers_say_which_files_they_take() {
    let t = TestHub::start().await;
    let cwd = t._home.path().display().to_string();
    let create = |name: &str, plugin: &str, driver: &str| {
        t.post("/v1/agents").json(&json!({
            "name": name, "plugin": plugin, "driver": driver, "role": "worker", "cwd": cwd,
        }))
    };
    assert_eq!(
        create("codexer", "codex", "codex-native")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    assert_eq!(
        create("clauder", "claude", "claude-native")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    assert_eq!(
        create("buddy", "codebuddy", "codebuddy-native")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    // Cursor's CLI takes no images as such: a file goes in as a path its own Read tool
    // opens, so every kind is accepted rather than refused (docs/TODO.md §7).
    assert_eq!(
        create("cursorer", "cursor", "cursor-native")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    // Antigravity's native driver keeps image/PDF attachments on persistent stream-json
    // via path references for its native multimodal `read_file` tool, so every kind is accepted.
    assert_eq!(
        create("antigrav", "antigravity", "antigravity-native")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    // With's native driver accepts images and text, not PDFs.
    assert_eq!(
        create("wither", "with", "with-native")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );

    let codex: Value = t
        .get("/v1/agents/codexer/transcript")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(codex["driver"], "codex-native");
    assert_eq!(
        codex["capabilities"]["attachments"],
        json!({ "image": true, "pdf": true, "text": true })
    );
    let claude: Value = t
        .get("/v1/agents/clauder/transcript")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        claude["capabilities"]["attachments"],
        json!({ "image": true, "pdf": true, "text": true })
    );
    let buddy: Value = t
        .get("/v1/agents/buddy/transcript")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        buddy["capabilities"]["attachments"],
        json!({ "image": true, "pdf": true, "text": true })
    );
    let cursor: Value = t
        .get("/v1/agents/cursorer/transcript")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cursor["driver"], "cursor-native");
    assert_eq!(
        cursor["capabilities"]["attachments"],
        json!({ "image": true, "pdf": true, "text": true })
    );
    let antigrav: Value = t
        .get("/v1/agents/antigrav/transcript")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(antigrav["driver"], "antigravity-native");
    assert_eq!(
        antigrav["capabilities"]["attachments"],
        json!({ "image": true, "pdf": true, "text": true })
    );
    let wither: Value = t
        .get("/v1/agents/wither/transcript")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wither["driver"], "with-native");
    assert_eq!(
        wither["capabilities"]["attachments"],
        json!({ "image": true, "pdf": false, "text": true })
    );

    // No CLI process is needed: the driver's answer is known without one.
    let resp = t
        .post("/v1/agents/wither/messages")
        .json(&json!({
            "text": "read this",
            "attachments": [{ "name": "spec.pdf", "mime": "application/pdf", "data": "JVBERg==" }],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let offered = resp.text().await.unwrap();
    assert!(offered.contains("spec.pdf"), "{offered}");
    assert!(offered.contains("PDFs"), "{offered}");
    assert!(offered.contains("with-native"), "{offered}");
    assert!(offered.contains("images, text"), "{offered}");
}

/// docs/DESIGN.md §11: the file API reads a workspace without changing it — relative or
/// absolute paths, and nothing outside the root.
#[tokio::test]
async fn files_are_read_inside_a_workspace() {
    let t = TestHub::start().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join("src")).unwrap();
    std::fs::write(ws.path().join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(ws.path().join("bin.dat"), [0u8, 1, 2, 3]).unwrap();
    let created = t
        .post("/v1/agents")
        .json(&json!({
            "name": "reader", "plugin": "claude", "role": "worker",
            "cwd": ws.path().display().to_string(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    // The root: directories first, then by name.
    let tree: FileTreeResponse = t
        .get("/v1/agents/reader/files/tree")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tree.path, "");
    let names: Vec<&str> = tree.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["src", "bin.dat"]);
    assert_eq!(tree.entries[0].kind, FileKind::Dir);
    assert_eq!(tree.entries[1].kind, FileKind::File);
    assert_eq!(tree.entries[1].size, Some(4));

    // One directory of it, with paths relative to the root.
    let src: FileTreeResponse = t
        .get("/v1/agents/reader/files/tree?path=src")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(src.path, "src");
    assert_eq!(src.entries[0].path, "src/main.rs");

    // A text file comes with its text, a binary one without.
    let text: FileContentResponse = t
        .get("/v1/agents/reader/files/content?path=src/main.rs")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(text.text.as_deref(), Some("fn main() {}\n"));
    assert!(!text.binary && !text.truncated);
    assert_eq!(text.size, 13);
    assert!(text.abs_path.ends_with("main.rs"), "{}", text.abs_path);

    let binary: FileContentResponse = t
        .get("/v1/agents/reader/files/content?path=bin.dat")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(binary.binary);
    assert_eq!(binary.text, None);
    assert_eq!(binary.size, 4);

    // Which strings name something inside the workspace: one answer per input, in order.
    let abs = ws.path().join("bin.dat").display().to_string();
    let resolved: ResolvePathsResponse = t
        .post("/v1/agents/reader/files/resolve")
        .json(&json!({ "paths": ["src/main.rs", abs, "../escape", "nope.txt"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let paths: Vec<Option<&str>> = resolved.entries.iter().map(|e| e.path.as_deref()).collect();
    assert_eq!(paths, [Some("src/main.rs"), Some("bin.dat"), None, None]);
    assert_eq!(resolved.entries[1].kind, Some(FileKind::File));
    assert_eq!(resolved.entries[3].input, "nope.txt");

    // No git repository: no status to show, and no error either.
    let status: FileStatusResponse = t
        .get("/v1/agents/reader/files/status")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!status.git);
    assert!(status.entries.is_empty());

    // Name search reaches every folder, not only what a client loaded.
    let found: FileSearchResponse = t
        .get("/v1/agents/reader/files/search?q=MAIN")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(found.paths, ["src/main.rs"]);
    assert!(!found.truncated);
    assert_eq!(
        t.get("/v1/agents/reader/files/search?q=")
            .send()
            .await
            .unwrap()
            .json::<FileSearchResponse>()
            .await
            .unwrap()
            .paths,
        Vec::<String>::new()
    );

    // Out of the workspace is refused; missing is not found; a bad ref is the caller's.
    let escape = t
        .get("/v1/agents/reader/files/tree?path=../")
        .send()
        .await
        .unwrap();
    assert_eq!(escape.status(), StatusCode::FORBIDDEN);
    let body: Value = escape.json().await.unwrap();
    assert_eq!(body["error"]["code"], "forbidden");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside the workspace"),
        "{body}"
    );
    assert_eq!(
        t.get("/v1/agents/reader/files/content?path=nope.txt")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.get("/v1/agents/reader/files/tree?ref=--output=x")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

/// The same API on a run (its checkout) and a task (its worktree, which a task may not have).
#[tokio::test]
async fn files_are_read_in_a_run_and_task_scope() {
    let t = TestHub::start().await;
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("notes.md"), "hi\n").unwrap();
    let created = t
        .post("/v1/agents")
        .json(&json!({
            "name": "planner", "plugin": "external", "role": "worker",
            "cwd": ws.path().display().to_string(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    // A directory outside version control: the run works in place, so its files are these.
    let created = t
        .post("/v1/runs")
        .json(&json!({ "request": "look at the notes", "planner": "planner" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let run: Run = created.json().await.unwrap();
    assert!(run.in_place);

    let tree: FileTreeResponse = t
        .get(&format!("/v1/runs/{}/files/tree", run.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = tree.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["notes.md"]);

    // A task that has not started has no worktree to read, and an unknown run is not found.
    assert_eq!(
        t.get(&format!("/v1/runs/{}/tasks/nope/files/tree", run.id))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.get("/v1/runs/0000/files/tree")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

/// docs/DESIGN.md §11: the commit graph of a run (its base, its own branch and its tasks')
/// and of an agent's repository, and what one commit changed.
#[tokio::test]
async fn commit_graph_and_commit_diff() {
    // The run's lead is a real plugin agent, so the run gets a checkout; its CLI is not
    // there, so the kickoff it is handed never starts a process.
    let t = TestHub::start_with(|config| {
        config.plugins.insert(
            "claude".into(),
            crossagents_plugins::PluginConfig {
                native_command: vec!["crossagents-test-no-such-cli".into()],
                ..Default::default()
            },
        );
    })
    .await;
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q", "-b", "main"]);
    std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
    let root = commit(repo.path(), "one");
    let cwd = repo.path().display().to_string();

    for name in ["planner", "watcher"] {
        let created = t
            .post("/v1/agents")
            .json(&json!({
                "name": name, "plugin": "claude", "role": "worker", "cwd": cwd,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            created.status(),
            StatusCode::CREATED,
            "{}",
            created.text().await.unwrap()
        );
    }

    // A run in a repository gets its own branch, in a checkout of its own.
    let created = t
        .post("/v1/runs")
        .json(&json!({ "request": "look at the history", "planner": "planner" }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        StatusCode::CREATED,
        "{}",
        created.text().await.unwrap()
    );
    let run: Run = created.json().await.unwrap();
    assert!(!run.in_place);

    let graph: CommitGraph = t
        .get(&format!("/v1/runs/{}/graph", run.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(graph.base_branch.as_deref(), Some("main"));
    assert_eq!(graph.run_branch.as_deref(), Some(run.branch.as_str()));
    let refs: Vec<(&str, GraphRefKind)> = graph
        .refs
        .iter()
        .map(|entry| (entry.name.as_str(), entry.kind))
        .collect();
    assert!(refs.contains(&("main", GraphRefKind::Base)), "{refs:?}");
    assert!(
        refs.contains(&(run.branch.as_str(), GraphRefKind::Run)),
        "{refs:?}"
    );
    let base = graph
        .refs
        .iter()
        .find(|entry| entry.kind == GraphRefKind::Base)
        .unwrap();
    assert_eq!(base.sha, root);
    // The run branch has no commit of its own yet: both refs name the base commit.
    let commit = graph
        .commits
        .iter()
        .find(|commit| commit.sha == root)
        .expect("the base commit is in the graph");
    let mut named = commit.refs.clone();
    named.sort();
    let mut expected = vec!["main".to_owned(), run.branch.clone()];
    expected.sort();
    assert_eq!(named, expected);
    assert!(commit.parents.is_empty());
    assert!(!graph.truncated);

    // An agent's own repository: its HEAD and its local branches.
    let agent: CommitGraph = t
        .get("/v1/agents/watcher/graph")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(agent.base_branch.is_none() && agent.run_branch.is_none());
    assert!(
        agent
            .refs
            .iter()
            .any(|entry| entry.kind == GraphRefKind::Head && entry.sha == root),
        "{:?}",
        agent.refs
    );
    assert!(
        agent
            .refs
            .iter()
            .any(|entry| entry.kind == GraphRefKind::Other && entry.name == "main"),
        "{:?}",
        agent.refs
    );
    assert_eq!(agent.commits[0].sha, root);

    // One commit's diff: a root commit against the empty tree, in both scopes.
    let changes: ChangesResponse = t
        .get(&format!("/v1/runs/{}/commits/{root}/diff", run.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(changes.base, "");
    assert_eq!(changes.head, root);
    assert!(changes.diff.contains("+one"), "{}", changes.diff);
    assert!(!changes.truncated);
    let changes: ChangesResponse = t
        .get(&format!("/v1/agents/watcher/commits/{root}/diff"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(changes.diff.contains("+one"), "{}", changes.diff);

    // A sha that is not one is refused before git sees it; one that names nothing is 404.
    for bad in ["abc", "HEAD", "not-a-sha", "ABCDEF"] {
        let resp = t
            .get(&format!("/v1/runs/{}/commits/{bad}/diff", run.id))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(
        t.get(&format!("/v1/runs/{}/commits/deadbeef/diff", run.id))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let limited: CommitGraph = t
        .get(&format!("/v1/runs/{}/graph?limit=1", run.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(limited.commits.len(), 1);
    // An unknown run or agent has no graph.
    assert_eq!(
        t.get("/v1/runs/0000/graph").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        t.get("/v1/agents/nobody/graph")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

/// Runs git in `dir`, returning its trimmed stdout; panics when git says no.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Commits everything in `dir` as `message`, returning the commit's sha.
fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(
        dir,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            message,
        ],
    );
    git(dir, &["rev-parse", "HEAD"])
}

// ---------------------------------------------------------------------------------------
// Images of a tool call's parameters

/// A png's first bytes, which is all the API reads to tell a png from a file named `.png`.
const PNG: &[u8] = &[
    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
];

/// An svg's opening, declaration and comment included.
const SVG: &[u8] = b"<?xml version=\"1.0\"?>\n<!-- a screenshot's artwork -->\n<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"/>";

/// A hub with one agent named `painter` whose working directory is `ws`.
async fn painter(t: &TestHub, ws: &Path) {
    let created = t
        .post("/v1/agents")
        .json(&json!({
            "name": "painter", "plugin": "claude", "role": "worker",
            "cwd": ws.display().to_string(),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
}

/// The API's refusal of an image request, as the error body carries it.
async fn refusal(response: reqwest::Response) -> (StatusCode, String) {
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap().to_owned();
    assert!(body["error"]["code"].is_string(), "no error code: {body}");
    (status, message)
}

/// `GET /v1/agents/{key}/files/image`: the bytes of an image a tool call named, from the
/// agent's working directory or the system temp directory, png/jpg/gif/webp/bmp/svg only.
#[tokio::test]
async fn an_image_is_served_from_the_working_directory_or_the_temp_directory() {
    let t = TestHub::start().await;
    let base = tempfile::tempdir().unwrap();
    let ws = base.path().join("ws");
    std::fs::create_dir_all(ws.join("renders")).unwrap();
    std::fs::write(ws.join("shot.png"), PNG).unwrap();
    std::fs::write(ws.join("renders/icon.svg"), SVG).unwrap();
    painter(&t, &ws).await;

    // A relative path, from the working directory.
    let response = t
        .get("/v1/agents/painter/files/image?path=shot.png")
        .send()
        .await
        .unwrap();
    let image = an_image(response, "image/png", PNG).await;
    assert!(image.path.ends_with("shot.png"), "{}", image.path);

    // An absolute path names the same file.
    let response = t.image(&ws.join("shot.png")).send().await.unwrap();
    an_image(response, "image/png", PNG).await;

    // An svg comes back too, as a `data:` URL a page shows without running its script.
    let response = t
        .get("/v1/agents/painter/files/image?path=renders/icon.svg")
        .send()
        .await
        .unwrap();
    an_image(response, "image/svg+xml", SVG).await;

    // A screenshot a tool wrote to the temp directory, by its absolute path.
    let temp = tempfile::tempdir_in(std::env::temp_dir()).unwrap();
    let pasted = temp.path().join("paste #1&2.png");
    std::fs::write(&pasted, PNG).unwrap();
    let response = t.image(&pasted).send().await.unwrap();
    an_image(response, "image/png", PNG).await;
}

/// The image a response carries, checked: JSON with its type, size and the same bytes,
/// base64 (what a page turns into `data:${mime};base64,${data}`).
async fn an_image(response: reqwest::Response, mime: &str, bytes: &[u8]) -> ImageContent {
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/json");
    let image: ImageContent = response.json().await.unwrap();
    assert_eq!(image.mime, mime);
    assert_eq!(image.size, bytes.len() as u64);
    assert_eq!(STANDARD.decode(&image.data).unwrap(), bytes);
    image
}

/// Everything the image API does not serve: a path out of the allowed directories (through
/// `..` or a symlink), a file that is not an image, an extension that lies, a file too big,
/// nothing at all.
#[tokio::test]
async fn what_is_not_an_allowed_image_is_refused_with_the_reason() {
    let t = TestHub::start().await;
    let base = tempfile::tempdir().unwrap();
    let ws = base.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let outside = base.path().join("secret.png");
    std::fs::write(&outside, PNG).unwrap();
    std::fs::write(ws.join("shot.png"), PNG).unwrap();
    std::fs::write(ws.join("notes.txt"), "just words\n").unwrap();
    std::fs::write(ws.join("fake.png"), "not a png at all").unwrap();
    // 10 MB + 1 byte, spread out rather than written: only its size matters here.
    let big = std::fs::File::create(ws.join("big.png")).unwrap();
    big.set_len(10 * 1024 * 1024 + 1).unwrap();
    drop(big);
    painter(&t, &ws).await;

    // `..` climbs out of the working directory, and the temp directory is entered by
    // absolute path only, so the file next to it is out of reach by that name.
    let response = t
        .get("/v1/agents/painter/files/image?path=../secret.png")
        .send()
        .await
        .unwrap();
    let (status, message) = refusal(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(message.contains("outside"), "{message}");

    // A path that leaves both directories, named absolutely.
    let response = t
        .image(&std::env::current_exe().unwrap())
        .send()
        .await
        .unwrap();
    let (status, message) = refusal(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(message.contains("outside"), "{message}");

    // A symlink that leads out is judged by where it leads.
    match symlink(&std::env::current_exe().unwrap(), &ws.join("link.png")) {
        Ok(()) => {
            let response = t
                .get("/v1/agents/painter/files/image?path=link.png")
                .send()
                .await
                .unwrap();
            let (status, message) = refusal(response).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{message}");
            assert!(message.contains("outside"), "{message}");
        }
        // Windows without the privilege to make one (no Developer Mode): nothing to test.
        Err(err) => eprintln!("skipping the symlink case: cannot create one here ({err})"),
    }

    // Not an image at all.
    let response = t
        .get("/v1/agents/painter/files/image?path=notes.txt")
        .send()
        .await
        .unwrap();
    let (status, message) = refusal(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains("is not an image"), "{message}");

    // An extension that does not match the bytes.
    let response = t
        .get("/v1/agents/painter/files/image?path=fake.png")
        .send()
        .await
        .unwrap();
    let (status, message) = refusal(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains("does not start like a png"), "{message}");

    // Too big.
    let response = t
        .get("/v1/agents/painter/files/image?path=big.png")
        .send()
        .await
        .unwrap();
    let (status, message) = refusal(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains("at most 10 MB"), "{message}");

    // Nothing there, and nothing named.
    let response = t
        .get("/v1/agents/painter/files/image?path=nope.png")
        .send()
        .await
        .unwrap();
    assert_eq!(refusal(response).await.0, StatusCode::NOT_FOUND);
    let response = t
        .get("/v1/agents/painter/files/image")
        .send()
        .await
        .unwrap();
    let (status, message) = refusal(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(message.contains("path is missing"), "{message}");
}

/// A symlink at `link` pointing to `target`, where the platform allows one.
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(std::io::Error::other("no symlinks here"))
    }
}

/// What `GET /v1/plugins` says is running now for `claude`, if anything.
async fn installing(t: &TestHub) -> Option<String> {
    let list: ListPluginsResponse = t
        .get("/v1/plugins")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    list.plugins
        .iter()
        .find(|p| p.name == "claude")
        .and_then(|p| p.cli.as_ref())
        .and_then(|cli| cli.installing.clone())
}

#[tokio::test]
async fn model_visibility_changes_are_persisted_and_announced_to_other_pickers() {
    let t = TestHub::start_with(|config| {
        config.plugins.insert(
            "catalog-test".into(),
            crossagents_plugins::PluginConfig {
                command: vec!["node".into(), "--version".into()],
                models: vec!["alpha".into(), "beta".into()],
                ..Default::default()
            },
        );
    })
    .await;
    let mut events = t.hub.bus.subscribe();
    for shown in [json!(["beta"]), Value::Null] {
        let response = t
            .post("/v1/plugins/catalog-test/models")
            .json(&json!({"shown": shown}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let plugin: crossagents_api_types::PluginInfo = response.json().await.unwrap();
        let expected = if shown.is_null() {
            vec!["alpha", "beta"]
        } else {
            vec!["beta"]
        };
        assert_eq!(plugin.models, expected);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if matches!(events.recv().await.unwrap().kind, crossagents_core::EventKind::PluginChanged { name } if name == "catalog-test") { break; }
            }
        }).await.expect("a mounted picker must learn about the visibility change");
        let list: ListPluginsResponse = t
            .get("/v1/plugins")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            list.plugins
                .iter()
                .find(|p| p.name == "catalog-test")
                .unwrap()
                .models,
            expected
        );
    }
}

/// docs/DESIGN.md §9.3 / crates/hub/src/install.rs: the list says which CLI has an install or
/// upgrade in progress, so the GUI disables its button instead of meeting the 409; once the
/// job ends the field is empty again (it is kept in memory only).
#[tokio::test]
async fn plugins_report_an_install_in_progress_and_forget_it_afterwards() {
    // A description whose install command only waits: nothing is installed, and the state
    // can be read while it runs, even when the machine has no network access.
    let slow: Vec<String> = if cfg!(windows) {
        [
            "powershell.exe",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Start-Sleep 2",
        ]
        .map(str::to_owned)
        .to_vec()
    } else {
        ["sleep", "2"].map(str::to_owned).to_vec()
    };
    let t = TestHub::start_with(|config| {
        config.plugins.insert(
            "claude".into(),
            crossagents_plugins::PluginConfig {
                install: crossagents_drivers::locate::Install {
                    methods: vec![crossagents_drivers::locate::InstallMethod {
                        id: "native".into(),
                        run: slow,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                ..Default::default()
            },
        );
    })
    .await;

    assert_eq!(installing(&t).await, None, "nothing runs at start");

    let accepted = t.post("/v1/plugins/claude/install").send().await.unwrap();
    assert_eq!(
        accepted.status(),
        StatusCode::ACCEPTED,
        "{}",
        accepted.text().await.unwrap()
    );

    // While it runs, the list says so -- and a second request is refused, as the button was
    // meant to prevent.
    assert_eq!(installing(&t).await.as_deref(), Some("install"));
    let again = t.post("/v1/plugins/claude/install").send().await.unwrap();
    assert_eq!(again.status(), StatusCode::CONFLICT);

    // When it ends the field is empty again: nothing is running any more.
    for _ in 0..100 {
        if installing(&t).await.is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(installing(&t).await, None);
}

/// What a run did stays in its workspace after the run is gone (docs/tasks/R1.md §3):
/// `GET /v1/history?repo=` and the work group's `history` both keep a deleted round.
#[tokio::test]
async fn run_history_outlives_the_run() {
    use std::path::PathBuf;

    use crossagents_api_types::{ListHistoryResponse, WorkDetail};
    use crossagents_core::{
        AgentId, HistoryTask, RunConfig, RunHistory, RunStatus, TaskStatus, Work, WorkId,
    };

    let t = TestHub::start().await;
    let store = t.hub.bus.store().clone();
    let now = chrono::Utc::now();
    let work = Work {
        id: WorkId::new(),
        title: "登录页".into(),
        repo: PathBuf::from("/repo"),
        lead: AgentId::new(),
        node: None,
        created_at: now,
        updated_at: now,
    };
    store.insert_work(&work).await.unwrap();
    let run = Run {
        origin_chat_id: None,
        work_id: Some(work.id),
        node: None,
        worktrees_root: None,
        continuation: None,
        landed: None,
        lead_note: None,
        summary: None,
        checks: Vec::new(),
        checks_state: None,
        id: crossagents_core::RunId::new(),
        title: "登录页改版".into(),
        request: "登录页改版：布局和错误提示文案。".into(),
        planner: AgentId::new(),
        status: RunStatus::Completed,
        config: RunConfig {
            worker: AgentId::new(),
            escalate: None,
            reviewer: None,
            auto_approve: false,
            max_parallel: 3,
            max_attempts: 3,
            team: Vec::new(),
            policy: Default::default(),
        },
        repo: PathBuf::from("/repo"),
        base_branch: "main".into(),
        branch: "crossagents/login".into(),
        in_place: false,
        mode: None,
        note: None,
        plan: Vec::new(),
        checks_snapshot: None,
        created_at: now,
        updated_at: now,
    };
    store.insert_run(&run).await.unwrap();
    let history = RunHistory {
        run_id: run.id,
        work_id: run.work_id,
        repo: run.repo.clone(),
        title: run.title.clone(),
        request: run.request.clone(),
        status: run.status,
        summary: Some("两个按钮加好了。".into()),
        note: None,
        base_branch: run.base_branch.clone(),
        branch: run.branch.clone(),
        landed: None,
        tasks: vec![HistoryTask {
            key: "a".into(),
            title: "布局与按钮".into(),
            assignee: Some("Rex".into()),
            model: Some("claude-haiku-4-5".into()),
            status: TaskStatus::Merged,
        }],
        merged_commits: vec!["c0ffee1".into()],
        created_at: run.created_at,
        ended_at: Some(now),
        deleted: false,
    };
    store.upsert_run_history(&history).await.unwrap();
    // One in another workspace, which must not show up in this one's history.
    store
        .upsert_run_history(&RunHistory {
            run_id: crossagents_core::RunId::new(),
            work_id: None,
            repo: PathBuf::from("/other"),
            title: "别的".into(),
            ..history.clone()
        })
        .await
        .unwrap();

    let listed: ListHistoryResponse = t
        .get("/v1/history?repo=%2Frepo")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.history.len(), 1);
    assert_eq!(listed.history[0].run_id, run.id);
    assert_eq!(
        listed.history[0].summary.as_deref(),
        Some("两个按钮加好了。")
    );
    assert_eq!(listed.history[0].tasks[0].assignee.as_deref(), Some("Rex"));
    assert!(!listed.history[0].deleted);

    // No repo: every workspace's history.
    let all: ListHistoryResponse = t
        .get("/v1/history")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(all.history.len(), 2);

    // The work group carries its rounds' history, deleted ones too.
    let detail: WorkDetail = t
        .get(&format!("/v1/works/{}", work.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail.runs.len(), 1);
    assert_eq!(detail.history.len(), 1);
    assert_eq!(detail.history[0].run_id, run.id);

    // The run goes; the record stays, marked as deleted.
    store.delete_run(run.id).await.unwrap();
    let listed: ListHistoryResponse = t
        .get("/v1/history?repo=%2Frepo")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.history.len(), 1);
    assert!(listed.history[0].deleted);
    assert_eq!(listed.history[0].tasks.len(), 1);
}

/// `GET /v1/background` lists every agent's reminders and watches by name, and
/// `DELETE /v1/background/reminders/{id}` cancels one as `remind_cancel` would.
#[tokio::test]
async fn the_background_board_lists_reminders_and_watches_and_cancels_a_reminder() {
    use crossagents_api_types::BackgroundResponse;
    use crossagents_core::{AgentId, Reminder, Watch, WatchOn, WatchTarget};

    let t = TestHub::start().await;
    let luna: Agent = t.create("Luna").await.json().await.unwrap();
    let vega: Agent = t.create("Vega").await.json().await.unwrap();
    let store = t.hub.bus.store().clone();
    let now = chrono::Utc::now();
    let later = |id: &str, minutes: i64| Reminder {
        id: id.into(),
        owner: luna.id,
        due_at: now + chrono::Duration::minutes(minutes),
        note: format!("check {id}"),
        task: None,
        only_if_open: false,
        wait_expired: false,
        created_at: now,
    };
    store.insert_reminder(&later("r-late", 90)).await.unwrap();
    store.insert_reminder(&later("r-soon", 30)).await.unwrap();
    store
        .insert_watch(&Watch {
            id: "w-1".into(),
            owner: luna.id,
            target: WatchTarget::Agent { agent_id: vega.id },
            on: vec![WatchOn::Done, WatchOn::Failed],
            created_at: now,
            expires_at: None,
            chain: 0,
            health: Default::default(),
        })
        .await
        .unwrap();
    store
        .insert_watch(&Watch {
            id: "w-gone".into(),
            owner: luna.id,
            target: WatchTarget::Agent {
                agent_id: AgentId::new(),
            },
            on: vec![WatchOn::Any],
            created_at: now,
            expires_at: None,
            chain: 0,
            health: Default::default(),
        })
        .await
        .unwrap();

    let board: BackgroundResponse = t
        .get("/v1/background")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ids: Vec<_> = board
        .reminders
        .iter()
        .map(|r| r.reminder.id.as_str())
        .collect();
    assert_eq!(ids, ["r-soon", "r-late"], "soonest first");
    assert!(board.reminders.iter().all(|r| r.owner_name == "Luna"));
    assert_eq!(board.watches.len(), 2);
    let w = board.watches.iter().find(|w| w.watch.id == "w-1").unwrap();
    assert_eq!(w.owner_name, "Luna");
    assert_eq!(w.target_name, "Vega");
    assert!(board.verifying.is_empty());

    // The read token may look, not cancel.
    let refused = t
        .client
        .delete(t.url("/v1/background/reminders/r-soon"))
        .bearer_auth(&t.hub.read_token)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    let cancelled = t
        .delete("/v1/background/reminders/r-soon")
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::NO_CONTENT);
    let left = store.list_reminders(Some(luna.id)).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, "r-late");

    let again = t
        .delete("/v1/background/reminders/r-soon")
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn transcript_supports_progressive_pagination_slim_tools_and_gzip() {
    use crossagents_api_types::{ToolCallDetailResponse, Transcript, TranscriptItem};
    use crossagents_core::{EventKind, MessageId, StopReason, ToolDetail, ToolStatus};

    let t = TestHub::start().await;
    let agent: Agent = t.create("Luna").await.json().await.unwrap();
    let store = t.hub.bus.store();

    let mut msgs = Vec::new();
    for i in 0..4 {
        let m = MessageId::new();
        msgs.push(m);
        store
            .append_event(EventKind::AgentInput {
                id: agent.id,
                message_id: m,
                text: format!("prompt {i}"),
                from: None,
                reply_to: None,
                thread: None,
                reply_excerpt: None,
                attachments: Vec::new(),
                session_refs: Vec::new(),
                notices: Vec::new(),
                queued: false,
                queued_reason: None,
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentTurnStarted {
                id: agent.id,
                message_id: m,
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentToolCall {
                id: agent.id,
                tool_call_id: format!("tool-{i}"),
                title: format!("exec {i}"),
                kind: Some("bash".into()),
                status: ToolStatus::Completed,
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentToolDetail {
                id: agent.id,
                tool_call_id: format!("tool-{i}"),
                detail: ToolDetail {
                    command: Some(format!("echo {i}")),
                    output: Some("x".repeat(400)),
                    ..ToolDetail::default()
                },
            })
            .await
            .unwrap();
        store
            .append_event(EventKind::AgentTurnCompleted {
                id: agent.id,
                message_id: m,
                stop_reason: StopReason::EndTurn,
            })
            .await
            .unwrap();
    }

    // 1. Progressive slim page: latest 2 turns, tool details stripped with `has_detail: Some(true)`.
    let page1: Transcript = t
        .get(&format!("/v1/agents/{}/transcript?limit=2&slim=true", agent.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page1.total_turns, Some(4));
    assert_eq!(page1.has_more, Some(true));
    assert_eq!(page1.turns.len(), 2);
    assert_eq!(page1.turns[0].message_id, msgs[2]);
    assert_eq!(page1.turns[1].message_id, msgs[3]);
    match &page1.turns[1].items[0] {
        TranscriptItem::ToolCall {
            tool_call_id,
            output,
            detail,
            has_detail,
            ..
        } => {
            assert_eq!(tool_call_id, "tool-3");
            assert!(output.is_none());
            assert!(detail.is_none());
            assert_eq!(*has_detail, Some(true));
        }
        other => panic!("expected slim ToolCall, got {other:?}"),
    }

    // 2. Older page via `before` cursor.
    let page2: Transcript = t
        .get(&format!(
            "/v1/agents/{}/transcript?limit=2&before={}&slim=true",
            agent.id, msgs[2]
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page2.total_turns, Some(4));
    assert_eq!(page2.has_more, Some(false));
    assert_eq!(page2.turns.len(), 2);
    assert_eq!(page2.turns[0].message_id, msgs[0]);
    assert_eq!(page2.turns[1].message_id, msgs[1]);

    // 3. Lazy single-tool detail endpoint.
    let tool_res: ToolCallDetailResponse = t
        .get(&format!("/v1/agents/{}/tools/tool-3", agent.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tool_res.tool_call_id, "tool-3");
    assert_eq!(
        tool_res.detail.as_ref().and_then(|d| d.command.as_deref()),
        Some("echo 3")
    );

    // 4. HTTP gzip compression works on JSON responses and skips SSE streams.
    let gz_res = t
        .get(&format!("/v1/agents/{}/transcript", agent.id))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(gz_res.status(), StatusCode::OK);
    assert_eq!(
        gz_res
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok()),
        Some("gzip")
    );
    let sse_res = t
        .get("/v1/events?live=true")
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(sse_res.status(), StatusCode::OK);
    assert!(
        sse_res.headers().get("content-encoding").is_none(),
        "SSE streams must never be gzip-buffered"
    );
}


#[tokio::test]
async fn scoped_names_reroll_and_semantic_topic_work_end_to_end() {
    let t = TestHub::start().await;
    let project_dir = t.paths.home.join("CrossAgents");
    std::fs::create_dir_all(&project_dir).unwrap();

    // 1. Two unnamed agents in `CrossAgents` get `CA-<Word>-1` and `CA-<Word>-2` with distinct words.
    let a1: Agent = t
        .post("/v1/agents")
        .json(&json!({
            "plugin": "external",
            "role": "worker",
            "cwd": project_dir.display().to_string(),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let a2: Agent = t
        .post("/v1/agents")
        .json(&json!({
            "plugin": "external",
            "role": "worker",
            "cwd": project_dir.display().to_string(),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(a1.name.starts_with("CA-") && a1.name.ends_with("-1"), "a1 = {}", a1.name);
    assert!(a2.name.starts_with("CA-") && a2.name.ends_with("-2"), "a2 = {}", a2.name);
    assert_ne!(a1.name.split('-').nth(1), a2.name.split('-').nth(1));

    // 2. Standalone chat (empty cwd) gets `CH-<Word>-1`.
    let chat: Agent = t
        .post("/v1/agents")
        .json(&json!({ "plugin": "external", "role": "worker", "cwd": "" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(chat.name.starts_with("CH-") && chat.name.ends_with("-1"), "chat = {}", chat.name);

    // 3. Random reroll via `POST /v1/agents/{id}/name` with `random: true`.
    let rerolled: Agent = t
        .post(&format!("/v1/agents/{}/name", a1.id))
        .json(&json!({ "name": "", "random": true }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        rerolled.name.starts_with("CA-") && rerolled.name.ends_with("-3"),
        "rerolled = {}",
        rerolled.name
    );
    assert_eq!(rerolled.name_source, crossagents_core::NameSource::Generated);

    // 4. Bare greeting does not pollute topic; first substantive message distills semantic title.
    let resp = t
        .post(&format!("/v1/agents/{}/messages", a2.id))
        .json(&json!({ "text": "你好" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let after_hi: Agent = t
        .get(&format!("/v1/agents/{}", a2.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_hi.topic, None, "bare greeting must not lock topic");

    let resp = t
        .post(&format!("/v1/agents/{}/messages", a2.id))
        .json(&json!({ "text": "你看看能不能帮我修一下登录页超时" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let after_real: Agent = t
        .get(&format!("/v1/agents/{}", a2.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_real.topic.as_deref(), Some("修一下登录页超时"));
}

#[tokio::test]
async fn session_refs_record_clean_bubble_and_inject_context() {
    use crossagents_api_types::Transcript;
    use crossagents_core::{EventKind, MessageId, MessageSource, OutputStream, StopReason};

    let t = TestHub::start().await;
    let project_dir = t.paths.home.join("CrossAgents");
    std::fs::create_dir_all(&project_dir).unwrap();

    let source: Agent = t
        .post("/v1/agents")
        .json(&json!({
            "plugin": "external",
            "role": "worker",
            "cwd": project_dir.display().to_string(),
            "topic": "排查 ConPTY 句柄泄漏",
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Seven older turns are available through the snapshot, but the first
    // output must be outside the summary's six-turn budget.
    for i in 0..7 {
        let message_id=MessageId::new();
        for kind in [
            EventKind::AgentInput{id:source.id,message_id,text:format!("old {i}"),queued:false,
                from:Some(MessageSource::Human),reply_to:None,thread:None,reply_excerpt:None,
                attachments:vec![],session_refs:vec![],notices:vec![],queued_reason:None},
            EventKind::AgentTurnStarted{id:source.id,message_id},
            EventKind::AgentOutput{id:source.id,stream:OutputStream::Text,text:format!("hidden-output-{i}")},
            EventKind::AgentTurnCompleted{id:source.id,message_id,stop_reason:StopReason::EndTurn},
        ] {t.hub.bus.store().append_event(kind).await.unwrap();}
    }

    // Seed a completed turn in `source`.
    let m1 = MessageId::new();
    let store = t.hub.bus.store();
    store
        .append_event(EventKind::AgentInput {
            id: source.id,
            message_id: m1,
            text: "检查 conpty.rs 为什么 steer 返回 202".into(),
            queued: false,
            from: Some(MessageSource::Human),
            reply_to: None,
            thread: None,
            reply_excerpt: None,
            attachments: Vec::new(),
            session_refs: Vec::new(),
            notices: Vec::new(),
            queued_reason: None,
        })
        .await
        .unwrap();
    store
        .append_event(EventKind::AgentTurnStarted {
            id: source.id,
            message_id: m1,
        })
        .await
        .unwrap();
    store
        .append_event(EventKind::AgentOutput {
            id: source.id,
            stream: OutputStream::Text,
            text: "缺少 PROC_THREAD_ATTRIBUTE_HANDLE_LIST 导致句柄被并发子进程继承".into(),
        })
        .await
        .unwrap();
    store
        .append_event(EventKind::AgentTurnCompleted {
            id: source.id,
            message_id: m1,
            stop_reason: StopReason::EndTurn,
        })
        .await
        .unwrap();

    // Target external agent receives a message referencing `source`.
    let target: Agent = t
        .post("/v1/agents")
        .json(&json!({
            "plugin": "external",
            "role": "worker",
            "cwd": project_dir.display().to_string(),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let send_res = t
        .post(&format!("/v1/agents/{}/messages", target.id))
        .json(&json!({
            "text": "参考这个会话继续查一下同类问题",
            "session_refs": [{ "agent": source.id.to_string(), "mode": "summary" }],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(send_res.status(), StatusCode::ACCEPTED);

    // 1. Transcript keeps the bubble text clean while recording structured `session_refs`.
    let tr: Transcript = t
        .get(&format!("/v1/agents/{}/transcript", target.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(tr.turns.len(), 1);
    assert_eq!(tr.turns[0].input, "参考这个会话继续查一下同类问题");
    assert_eq!(tr.turns[0].session_refs.len(), 1);
    assert_eq!(tr.turns[0].session_refs[0].agent_id, source.id);
    assert_eq!(tr.turns[0].session_refs[0].name, source.name);
    assert_eq!(tr.turns[0].session_refs[0].topic.as_deref(), Some("排查 ConPTY 句柄泄漏"));
    assert_eq!(tr.turns[0].session_refs[0].project.as_deref(), Some("CrossAgents"));

    // 2. The agent's delivered prompt contains `<referenced_sessions>` + excerpt + snapshot file!
    let delivered = t.hub.runtime.take_external(target.id).await;
    assert_eq!(delivered.len(), 1);
    let prompt_text = &delivered[0].2;
    assert!(prompt_text.contains("<referenced_sessions>"), "{prompt_text}");
    assert!(prompt_text.contains(&source.id.to_string()), "{prompt_text}");
    assert!(prompt_text.contains("PROC_THREAD_ATTRIBUTE_HANDLE_LIST"), "{prompt_text}");
    assert!(!prompt_text.contains("hidden-output-0"));
    assert!(!prompt_text.contains("hidden-output-1"));
    assert!(prompt_text.contains("hidden-output-2"));
    let path=prompt_text.lines().find_map(|s|s.strip_prefix("snapshot_file: ")).unwrap();
    assert!(std::fs::read_to_string(path).unwrap().contains("hidden-output-0"));
    assert!(
        t.paths
            .home
            .join("session-refs")
            .join(format!("{}.md", source.id))
            .is_file(),
        "read-only markdown snapshot should be written on disk"
    );
}

#[tokio::test]
async fn session_background_jobs_run_and_can_be_listed_and_cancelled() {
    let t = TestHub::start().await;
    let cwd = t._home.path().display().to_string();
    let agent: Agent = t
        .post("/v1/agents")
        .json(&json!({
            "name": "builder",
            "plugin": "external",
            "cwd": cwd,
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let connect: Value = t
        .post(&format!("/v1/agents/{}/connect", agent.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let agent_token = connect["token"].as_str().unwrap();

    // Agent launches a hub-managed job through `/v1/me/jobs`.
    let cmd = if cfg!(windows) {
        "Start-Sleep -Seconds 30"
    } else {
        "sleep 30"
    };
    let created: crossagents_api_types::SessionJob = t
        .client
        .post(t.url("/v1/me/jobs"))
        .bearer_auth(agent_token)
        .json(&json!({ "command": cmd, "label": "long build" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.agent_id, agent.id);
    assert_eq!(created.label, "long build");
    assert_eq!(created.status, crossagents_api_types::SessionJobStatus::Running);

    // GUI/control routes see the running job.
    let list: crossagents_api_types::ListJobsResponse = t
        .get(&format!("/v1/agents/{}/jobs", agent.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(list.jobs.iter().any(|j| j.id == created.id));

    // Read-only token can view jobs, not cancel them.
    let read_get = t
        .client
        .get(t.url("/v1/jobs"))
        .bearer_auth(&t.hub.read_token)
        .send()
        .await
        .unwrap();
    assert_eq!(read_get.status(), StatusCode::OK);
    let read_del = t
        .client
        .delete(t.url(&format!("/v1/jobs/{}", created.id)))
        .bearer_auth(&t.hub.read_token)
        .send()
        .await
        .unwrap();
    assert_eq!(read_del.status(), StatusCode::FORBIDDEN);

    // Control cancel stops the job cleanly.
    let stopped: crossagents_api_types::SessionJob = t
        .delete(&format!("/v1/jobs/{}", created.id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        stopped.status,
        crossagents_api_types::SessionJobStatus::Cancelled
    );
}
