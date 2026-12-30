//! Synthetic data for the Linux hand test. The same container guard protects seeding and checks.
use super::*;
use crate::{
    execute::Access,
    model::Provider,
    plan::{Method, Request, Role, SharedEffect, batch::Selection},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Command};

const CLAUDE_PROJECTS: [(&str, usize); 4] = [
    ("Claude-Alpha", 3),
    ("Claude-Beta-missing", 2),
    ("Claude-MCP", 1),
    ("Claude-Settings-only", 0),
];

fn id(number: usize) -> String {
    format!("aaaaaaaa-0000-4000-8000-{number:012x}")
}

fn seed_claude(home: &Path) {
    let projects = home.join(".claude/projects");
    let mut settings = serde_json::Map::new();
    let mut history = String::new();
    let mut number = 0;
    for (name, count) in CLAUDE_PROJECTS {
        let project = home.join("projects").join(name);
        let folder = projects.join(claude::folder_name(&project));
        if !name.ends_with("-missing") && count > 0 {
            fs::create_dir_all(&project).unwrap();
        }
        let mut entry = json!({"hasTrustDialogAccepted":true});
        if name == "Claude-MCP" {
            entry["mcpServers"] = json!({"example":{"command":"example-only"}});
            entry["enabledMcpjsonServers"] = json!(["example"]);
            entry["allowedTools"] = json!(["Read"]);
            entry["exampleOpaqueField"] = json!({"dummy": "fixture-only"});
        }
        for at in 1..=count {
            number += 1;
            let id = id(number);
            let user = json!({
                "type":"user","sessionId":id,"cwd":project,"timestamp":"2026-01-05T12:00:00Z",
                "message":{"role":"user","content":format!("{name} session {at}")}
            });
            let title = json!({"type":"custom-title","sessionId":id,"customTitle":format!("{name} session {at}")});
            fs::create_dir_all(&folder).unwrap();
            fs::write(
                folder.join(format!("{id}.jsonl")),
                format!("{user}\n{title}\n"),
            )
            .unwrap();
            history.push_str(&format!(
                "{}\n",
                json!({"sessionId":id,"project":project,"display":"Synthetic prompt","pastedContents":{},"timestamp":1767614400000_i64})
            ));
            entry["lastSessionId"] = json!(id);
        }
        if matches!(name, "Claude-Alpha" | "Claude-Beta-missing" | "Claude-MCP") {
            fs::create_dir(folder.join("memory")).unwrap();
            fs::write(
                folder.join("memory/MEMORY.md"),
                "Synthetic private memory\n",
            )
            .unwrap();
        }
        if count == 0 {
            // A record for the first Claude-Alpha session under a different project path.
            // That prompt and project entry are outside the native Alpha purge scope.
            entry["lastSessionId"] = json!(id(1));
            history.push_str(&format!(
                "{}\n",
                json!({"sessionId":id(1),"project":project,"display":"Synthetic prompt outside Claude-Alpha","timestamp":1767614400000_i64})
            ));
        }
        settings.insert(project.to_str().unwrap().to_owned(), entry);
    }
    fs::write(home.join(".claude/history.jsonl"), history).unwrap();
    fs::write(
        home.join(".claude.json"),
        json!({"projects":settings}).to_string(),
    )
    .unwrap();
    fs::create_dir(projects.join("-unknown-empty")).unwrap();
    fs::create_dir_all(projects.join("-unknown-empty-memory/memory")).unwrap();
}

fn rollouts(home: &Path) -> BTreeMap<PathBuf, Value> {
    let snapshot = snapshot(home).unwrap();
    snapshot
        .keys()
        .filter(|p| p.starts_with("sessions") && p.extension().is_some_and(|ext| ext == "jsonl"))
        .map(|path| {
            let path = home.join(path);
            let text = fs::read_to_string(&path).unwrap();
            (
                path,
                serde_json::from_str(text.lines().next().unwrap()).unwrap(),
            )
        })
        .collect()
}

fn seed_codex(home: &Path) -> (String, Vec<String>) {
    let codex = home.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let mock = common::mock::Mock::start().unwrap();
    fs::write(
        codex.join("config.toml"),
        format!(
            r#"model = "gpt-5"
model_provider = "mock"
approval_policy = "never"
check_for_update_on_startup = false
[analytics]
enabled = false
[features]
plugins = false
[model_providers.mock]
name = "Synthetic local model"
base_url = "{}/v1"
env_key = "KLEANER_MOCK_API_KEY"
wire_api = "responses"
supports_websockets = false
requires_openai_auth = false
"#,
            mock.url()
        ),
    )
    .unwrap();

    let mut parent = String::new();
    let mut children = Vec::new();
    let mut history = String::new();
    for name in ["Codex-Review", "Codex-Missing"] {
        let project = home.join("projects").join(name);
        fs::create_dir_all(&project).unwrap();
        let before = rollouts(&codex);
        let output = Command::new("/bin/codex")
            .env_clear()
            .envs([
                ("HOME", "/home"),
                ("PATH", "/bin"),
                ("KLEANER_MOCK_API_KEY", "mock-key"),
            ])
            .current_dir(&project)
            .args([
                "--disable=plugins",
                "--no-daemon",
                "exec",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "review",
                "Review the synthetic project.",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "Codex fixture: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let fresh = rollouts(&codex);
        let fresh: Vec<_> = fresh
            .iter()
            .filter(|(path, _)| !before.contains_key(*path))
            .collect();
        assert_eq!(fresh.len(), 2, "{fresh:?}");
        let (_, main) = fresh
            .iter()
            .find(|(_, row)| row["payload"]["source"] == "exec")
            .unwrap();
        let main = main["payload"]["id"].as_str().unwrap();
        let (child_path, child) = fresh
            .iter()
            .find(|(_, row)| row["payload"]["source"]["subagent"] == "review")
            .unwrap();
        assert_eq!(child["payload"]["parent_thread_id"], main);
        if parent.is_empty() {
            parent = main.into();
        } else {
            // Both reviewed children belong to the first parent in the kit. Codex review
            // threads have no incoming spawn edge. Keep the second main thread as a survivor.
            let mut header = (*child).clone();
            header["payload"]["parent_thread_id"] = json!(parent);
            let text = fs::read_to_string(child_path).unwrap();
            let (_, rest) = text.split_once('\n').unwrap();
            fs::write(child_path, format!("{header}\n{rest}")).unwrap();
            fs::remove_dir(&project).unwrap();
        }
        children.push(child["payload"]["id"].as_str().unwrap().to_owned());
        history.push_str(&format!(
            "{}\n",
            json!({"session_id":main,"text":"Synthetic review","ts":1767614400})
        ));
    }
    fs::write(codex.join("history.jsonl"), history).unwrap();
    let markers = codex.join("tui-thread-reference-capabilities");
    fs::create_dir_all(&markers).unwrap();
    fs::write(markers.join(&parent), []).unwrap();
    (parent, children)
}

#[test]
#[ignore]
fn seed_and_check() {
    common::process::container().expect("use tests/hand-test-linux.sh");
    assert_eq!(env::var_os("HOME").as_deref(), Some("/home".as_ref()));
    for (program, expected) in [
        ("codex", "codex-cli 0.180.0"),
        ("claude", "2.1.358 (Claude Code)"),
    ] {
        let output = Command::new(format!("/bin/{program}"))
            .arg("--version")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    }
    let home = Path::new("/home");
    seed_claude(home);
    let (parent, children) = seed_codex(home);
    let lookup = |name: &str| env::var_os(name);
    let [codex, claude] = inventory::collect(&lookup, proc::Processes::read);
    assert_eq!(claude.empty_storage.len(), 2);
    assert_eq!(claude.without_sessions.len(), 1);
    let folders: Vec<_> = claude
        .empty_storage
        .iter()
        .map(|folder| folder.path.clone())
        .collect();
    let empty = plan::plan(
        &claude,
        None,
        &Request::PruneStorage(&folders),
        &plan::check_paths,
    );
    assert_eq!(empty.operations.len(), 2, "{empty:?}");

    let folder = run::neutral_folder();
    let version = |provider| run::find(provider, &folder).unwrap().version;
    let plan = |data: &inventory::ProviderData, request| {
        plan::plan(data, version(data.provider), &request, &plan::check_paths)
    };
    let primary = [parent];
    let delete = plan(&codex, Request::Delete(&primary));
    assert_eq!(delete.operations.len(), 1, "{delete:?}");
    let operation = &delete.operations[0];
    let Method::Run(commands) = &operation.method else {
        panic!("{operation:?}")
    };
    assert_eq!(commands.len(), 3, "{commands:?}");
    for child in children {
        assert!(
            operation
                .sessions
                .iter()
                .any(|s| s.id == child && s.role == Role::Subagent)
        );
        assert!(
            commands[..2]
                .iter()
                .any(|command| command.last() == Some(&child))
        );
    }
    let access = Access {
        env: &lookup,
        processes: &proc::Processes::read,
        find: &|| run::find(Provider::Claude, &folder),
        folder: &folder,
        timeout: execute::TIMEOUT,
        proceed: &|_| false,
    };
    let selected: Vec<_> = (1..=6).map(id).collect();
    let scope = Selection {
        selected,
        ..Selection::default()
    };
    let batch = execute::preview_batch(&scope, &access);
    let review = batch.batch.as_ref().unwrap();
    assert_eq!(review.projects.len(), 3, "{batch:?}");
    assert_eq!(batch.operations.len(), 3, "{batch:?}");
    assert!(batch.blocked.is_empty(), "{batch:?}");
    assert!(
        batch
            .operations
            .iter()
            .all(|op| matches!(op.method, Method::Purge { .. }))
    );
    assert!(
        batch
            .operations
            .iter()
            .flat_map(|op| &op.shared_changes)
            .all(|effect| matches!(
                effect,
                SharedEffect::ClaudeProjectSettings { .. }
                    | SharedEffect::ClaudePromptFilter { .. }
            ))
    );
    let preview = format!("{batch:?}");
    assert!(preview.contains("mcpServers: example"));
    assert!(preview.contains("allowedTools (1 saved entries)"));
    assert!(!preview.contains("example-only"));
    println!(
        "Verified three native Claude Purge previews, including MCP settings, two empty folders and two child-first deletes. Provider commands own changes to history and settings. Shared records can stay after Delete or Purge."
    );
}
