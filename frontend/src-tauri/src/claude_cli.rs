//! Runs the user's own Claude Code headless for the assistant and the meeting notes: finds the binary,
//! the Obsidian vault, and which MCP tools the user allowed.
//!
//! Nothing here names a server: the tools are discovered from the user's Claude Code (its MCP servers and
//! claude.ai connectors) and the user picks them in Preferences. Only picked tools reach Claude; the rest
//! are denied, which also keeps them out of the context. Hooks are disabled, and anything not allowed is
//! denied without asking.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_store::StoreExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const STORE_FILE: &str = "assistant-tools.json";
const STORE_KEY: &str = "catalog";
/// Local MCP servers take a few seconds to connect; the tool list is read once they have.
const DISCOVERY_WAIT: Duration = Duration::from_secs(12);
const DISCOVERY_RETRY_WAIT: Duration = Duration::from_secs(5);
const DISCOVERY_ATTEMPTS: usize = 3;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(90);
/// A model the API rejects: discovery only needs the session's first message, and no tokens are spent.
const DISCOVERY_MODEL: &str = "claude-tool-discovery";
/// With MCP tools that read private data, pages Claude may open are limited so it can't send data out in a URL.
const FETCH_ALLOWED_WITH_MCP: &str = "WebFetch(domain:wttr.in)";
/// Tool names that read: picked by default the first time tools are discovered.
const READ_PREFIXES: &[&str] = &["get", "list", "search", "read", "fetch", "find", "query", "lookup", "describe"];
const WRITE_WORDS: &[&str] =
    &["create", "update", "delete", "edit", "send", "post", "write", "set", "add", "remove", "move", "upload", "publish", "transition"];

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct McpServer {
    /// As Claude Code shows it, e.g. "claude.ai Notion".
    pub name: String,
    /// Prefix of its tool names: mcp__<key>__<tool>.
    pub key: String,
    /// connected, needs-auth, failed…
    pub status: String,
    /// Full tool names.
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolCatalog {
    pub servers: Vec<McpServer>,
    /// Full names of the tools the user allowed.
    pub enabled: Vec<String>,
    pub discovered_at: Option<String>,
}

/// Claude Code's name for a server's tools: "claude.ai Team Wiki" → "claude_ai_Team_Wiki".
fn server_key(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

fn tool_short_name(tool: &str) -> &str {
    tool.rsplit("__").next().unwrap_or(tool)
}

/// Whether a tool's name says it only reads (getJiraIssue, search_docs) and nothing says it writes.
pub fn looks_like_read(tool: &str) -> bool {
    let name = tool_short_name(tool).to_lowercase();
    READ_PREFIXES.iter().any(|p| name.starts_with(p)) && !WRITE_WORDS.iter().any(|w| name.contains(w))
}

/// Servers and their tools from Claude Code's `init` message.
fn servers_from_init(init: &Value) -> Vec<McpServer> {
    let tools: Vec<String> = init["tools"]
        .as_array()
        .map(|t| t.iter().filter_map(Value::as_str).filter(|t| t.starts_with("mcp__")).map(String::from).collect())
        .unwrap_or_default();
    init["mcp_servers"]
        .as_array()
        .map(|servers| {
            servers
                .iter()
                .filter_map(|s| {
                    let name = s["name"].as_str()?.to_string();
                    let key = server_key(&name);
                    let prefix = format!("mcp__{}__", key);
                    let mut own: Vec<String> = tools.iter().filter(|t| t.starts_with(&prefix)).cloned().collect();
                    own.sort();
                    Some(McpServer { name, key, status: s["status"].as_str().unwrap_or("unknown").to_string(), tools: own })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn pending_servers(init: &Value) -> usize {
    init["mcp_servers"]
        .as_array()
        .map(|s| s.iter().filter(|s| s["status"].as_str() == Some("pending")).count())
        .unwrap_or(0)
}

/// The first discovery picks the tools that read; later ones keep the user's picks and leave new tools off.
fn merge_discovery(previous: Option<&ToolCatalog>, servers: Vec<McpServer>, now: String) -> ToolCatalog {
    let found: Vec<&String> = servers.iter().flat_map(|s| s.tools.iter()).collect();
    let enabled = match previous.filter(|p| p.discovered_at.is_some()) {
        Some(previous) => found.into_iter().filter(|t| previous.enabled.contains(t)).cloned().collect(),
        None => found.into_iter().filter(|t| looks_like_read(t)).cloned().collect(),
    };
    ToolCatalog { servers, enabled, discovered_at: Some(now) }
}

/// Permission rules that keep every tool the user didn't pick away from Claude, and out of its context.
fn deny_rules(catalog: &ToolCatalog) -> Vec<String> {
    let mut deny = Vec::new();
    for server in &catalog.servers {
        let picked: Vec<&String> = server.tools.iter().filter(|t| catalog.enabled.contains(t)).collect();
        if picked.is_empty() {
            deny.push(format!("mcp__{}", server.key));
        } else {
            deny.extend(server.tools.iter().filter(|t| !catalog.enabled.contains(t)).cloned());
        }
    }
    deny
}

fn enabled_tools(catalog: &ToolCatalog) -> Vec<String> {
    catalog
        .servers
        .iter()
        .flat_map(|s| s.tools.iter())
        .filter(|t| catalog.enabled.contains(t))
        .cloned()
        .collect()
}

/// What a headless session may use besides its prompt.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTools {
    pub vault: Option<PathBuf>,
    pub catalog: ToolCatalog,
}

impl SessionTools {
    /// Settings file content and command line arguments for these tools.
    fn settings_and_args(&self, settings_path: &Path) -> (Value, Vec<String>) {
        let mcp = enabled_tools(&self.catalog);
        let settings = serde_json::json!({
            "disableAllHooks": true,
            "permissions": { "deny": deny_rules(&self.catalog) },
        });

        let mut builtin = Vec::new();
        if self.vault.is_some() {
            builtin.extend(["Read", "Grep", "Glob"]);
        }
        builtin.extend(["WebSearch", "WebFetch"]);
        let mut allowed = vec!["WebSearch".to_string(), if mcp.is_empty() { "WebFetch".into() } else { FETCH_ALLOWED_WITH_MCP.into() }];
        allowed.extend(mcp.iter().cloned());

        let mut args = vec![
            "--settings".to_string(),
            settings_path.to_string_lossy().into_owned(),
            "--tools".into(),
            builtin.join(","),
            "--allowedTools".into(),
            allowed.join(","),
            // Anything else is denied without asking, whatever the user's default permission mode is
            "--permission-mode".into(),
            "dontAsk".into(),
            "--no-session-persistence".into(),
        ];
        if mcp.is_empty() {
            args.push("--strict-mcp-config".into());
        }
        if let Some(vault) = &self.vault {
            args.push("--add-dir".into());
            args.push(vault.to_string_lossy().into_owned());
        }
        (settings, args)
    }

    /// Writes the settings file into `workdir` and returns the arguments that use it.
    pub fn prepare(&self, workdir: &Path, name: &str) -> Result<Vec<String>, String> {
        let settings_path = workdir.join(format!("{}-settings.json", name));
        let (settings, args) = self.settings_and_args(&settings_path);
        std::fs::write(&settings_path, settings.to_string())
            .map_err(|e| format!("Could not write the Claude settings: {}", e))?;
        Ok(args)
    }
}

// ---------- Machine ----------

/// Apps opened from the Finder don't get the shell's PATH, so look where installers put Claude Code.
pub fn find_claude() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let candidates = [
        home.join(".local/bin/claude"),
        home.join(".claude/local/claude"),
        PathBuf::from("/opt/homebrew/bin/claude"),
        PathBuf::from("/usr/local/bin/claude"),
    ];
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    let output = std::process::Command::new("/bin/zsh").args(["-ilc", "command -v claude"]).output().ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| PathBuf::from(line.trim()))
        .find(|p| p.is_absolute() && p.is_file())
}

/// The vault Obsidian has open, else the one used last, from Obsidian's own list of vaults.
fn vault_from_obsidian_config(config: &Value) -> Option<PathBuf> {
    let vaults = config["vaults"].as_object()?;
    vaults
        .values()
        .filter_map(|v| Some((v["open"].as_bool().unwrap_or(false), v["ts"].as_i64().unwrap_or(0), v["path"].as_str()?)))
        .max_by_key(|(open, ts, _)| (*open, *ts))
        .map(|(_, _, path)| PathBuf::from(path))
}

pub fn find_vault() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    let config = std::fs::read_to_string(home.join("Library/Application Support/obsidian/obsidian.json")).ok()?;
    vault_from_obsidian_config(&serde_json::from_str(&config).ok()?).filter(|p| p.is_dir())
}

pub fn workdir<R: Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?.join("assistant");
    std::fs::create_dir_all(&dir).map_err(|e| format!("Could not prepare the assistant folder: {}", e))?;
    Ok(dir)
}

/// A Claude Code process with piped I/O, ready to be given its arguments.
pub fn command(claude: &Path, workdir: &Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(claude);
    command
        .current_dir(workdir)
        // Launched from inside a Claude Code session, the child would refuse to start
        .env_remove("CLAUDECODE")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

pub fn session_tools<R: Runtime>(app: &AppHandle<R>) -> SessionTools {
    SessionTools { vault: find_vault(), catalog: load_catalog(app) }
}

/// Runs Claude Code once in print mode (`-p --output-format json` among `args`) and returns its reply.
pub async fn run_print(claude: &Path, workdir: &Path, args: &[String], prompt: &str, timeout: Duration) -> Result<String, String> {
    let mut child = command(claude, workdir)
        .args(args)
        .spawn()
        .map_err(|e| format!("Could not start Claude Code: {}", e))?;
    let mut stdin = child.stdin.take().ok_or("Claude Code has no input")?;
    stdin.write_all(prompt.as_bytes()).await.map_err(|e| e.to_string())?;
    drop(stdin);
    let mut stdout = child.stdout.take().ok_or("Claude Code has no output")?;
    let mut output = String::new();
    tokio::time::timeout(timeout, tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut output))
        .await
        .map_err(|_| "Claude Code took too long to answer".to_string())?
        .map_err(|e| e.to_string())?;
    let _ = child.wait().await;
    reply_from_print_output(&output)
}

/// The text of Claude Code's `--output-format json` result, or its error.
fn reply_from_print_output(output: &str) -> Result<String, String> {
    let result: Value =
        serde_json::from_str(output.trim()).map_err(|_| format!("Unexpected reply from Claude Code: {}", output.trim()))?;
    let reply = result["result"].as_str().unwrap_or_default().to_string();
    if result["is_error"].as_bool().unwrap_or(false) {
        return Err(if reply.is_empty() { "Claude Code failed".into() } else { reply });
    }
    Ok(reply)
}

/// A plain completion without tools, for text work such as summaries.
pub async fn complete(workdir: &Path, model: &str, system_prompt: &str, prompt: &str) -> Result<String, String> {
    let claude = find_claude()
        .ok_or("Claude Code was not found. Install it and sign in by running `claude` once in a terminal.")?;
    std::fs::create_dir_all(workdir).map_err(|e| format!("Could not prepare the assistant folder: {}", e))?;
    let settings_path = workdir.join("complete-settings.json");
    std::fs::write(&settings_path, serde_json::json!({ "disableAllHooks": true }).to_string())
        .map_err(|e| format!("Could not write the Claude settings: {}", e))?;
    let args: Vec<String> = [
        "-p", "--output-format", "json", "--model", model, "--effort", "medium", "--system-prompt", system_prompt,
        "--tools", "", "--permission-mode", "dontAsk", "--no-session-persistence", "--strict-mcp-config", "--settings",
    ]
    .iter()
    .map(|a| a.to_string())
    .chain(std::iter::once(settings_path.to_string_lossy().into_owned()))
    .collect();
    run_print(&claude, workdir, &args, prompt, Duration::from_secs(15 * 60)).await
}

// ---------- Catalog ----------

pub fn load_catalog<R: Runtime>(app: &AppHandle<R>) -> ToolCatalog {
    app.store(STORE_FILE)
        .ok()
        .and_then(|store| store.get(STORE_KEY))
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

fn save_catalog<R: Runtime>(app: &AppHandle<R>, catalog: &ToolCatalog) -> Result<(), String> {
    let store = app.store(STORE_FILE).map_err(|e| format!("Failed to access the assistant tools store: {}", e))?;
    store.set(STORE_KEY, serde_json::to_value(catalog).map_err(|e| e.to_string())?);
    store.save().map_err(|e| format!("Failed to save the assistant tools: {}", e))
}

fn user_message(text: &str) -> String {
    format!("{}\n", serde_json::json!({ "type": "user", "message": { "role": "user", "content": text } }))
}

/// Asks Claude Code which MCP servers and tools the user has. Spends no tokens: the model is one the
/// API rejects, and only the session's `init` message is read.
async fn discover(claude: &Path, workdir: &Path) -> Result<Vec<McpServer>, String> {
    let settings_path = workdir.join("discovery-settings.json");
    std::fs::write(&settings_path, serde_json::json!({ "disableAllHooks": true }).to_string())
        .map_err(|e| format!("Could not write the Claude settings: {}", e))?;
    let mut child = command(claude, workdir)
        .args(["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose"])
        .arg("--settings")
        .arg(&settings_path)
        .args(["--tools", "", "--permission-mode", "dontAsk", "--no-session-persistence", "--model", DISCOVERY_MODEL])
        .spawn()
        .map_err(|e| format!("Could not start Claude Code: {}", e))?;
    let mut stdin = child.stdin.take().ok_or("Claude Code has no input")?;
    let stdout = child.stdout.take().ok_or("Claude Code has no output")?;
    let mut lines = BufReader::new(stdout).lines();

    let read_servers = async {
        tokio::time::sleep(DISCOVERY_WAIT).await;
        let mut last = Vec::new();
        for attempt in 0..DISCOVERY_ATTEMPTS {
            if attempt > 0 {
                tokio::time::sleep(DISCOVERY_RETRY_WAIT).await;
            }
            stdin.write_all(user_message("ok").as_bytes()).await.map_err(|e| e.to_string())?;
            stdin.flush().await.map_err(|e| e.to_string())?;
            loop {
                let Some(line) = lines.next_line().await.map_err(|e| e.to_string())? else {
                    return Err("Claude Code stopped before listing its tools".to_string());
                };
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                if value["type"] == "system" && value["subtype"] == "init" {
                    last = servers_from_init(&value);
                    if pending_servers(&value) == 0 {
                        return Ok(last);
                    }
                    break;
                }
            }
        }
        // Some servers never finished connecting: list what is there
        Ok(last)
    };
    let result = tokio::time::timeout(DISCOVERY_TIMEOUT, read_servers)
        .await
        .map_err(|_| "Claude Code took too long to list its tools".to_string())?;
    let _ = child.start_kill();
    result
}

#[tauri::command]
pub async fn get_assistant_tools<R: Runtime>(app: AppHandle<R>) -> Result<ToolCatalog, String> {
    Ok(load_catalog(&app))
}

/// Lists the user's MCP tools again; new ones start unchecked.
#[tauri::command]
pub async fn discover_assistant_tools<R: Runtime>(app: AppHandle<R>) -> Result<ToolCatalog, String> {
    let claude = find_claude()
        .ok_or("Claude Code was not found. Install it and sign in by running `claude` once in a terminal.")?;
    let servers = discover(&claude, &workdir(&app)?).await?;
    let catalog = merge_discovery(Some(&load_catalog(&app)), servers, chrono::Utc::now().to_rfc3339());
    save_catalog(&app, &catalog)?;
    Ok(catalog)
}

#[tauri::command]
pub async fn set_assistant_tools<R: Runtime>(app: AppHandle<R>, enabled: Vec<String>) -> Result<ToolCatalog, String> {
    let mut catalog = load_catalog(&app);
    let known: Vec<&String> = catalog.servers.iter().flat_map(|s| s.tools.iter()).collect();
    catalog.enabled = enabled.into_iter().filter(|t| known.contains(&t)).collect();
    save_catalog(&app, &catalog)?;
    Ok(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(name: &str, tools: &[&str]) -> McpServer {
        let key = server_key(name);
        McpServer {
            name: name.into(),
            key: key.clone(),
            status: "connected".into(),
            tools: tools.iter().map(|t| format!("mcp__{}__{}", key, t)).collect(),
        }
    }

    fn tool(server_name: &str, t: &str) -> String {
        format!("mcp__{}__{}", server_key(server_name), t)
    }

    #[test]
    fn server_names_become_tool_prefixes() {
        assert_eq!(server_key("claude.ai Team Wiki"), "claude_ai_Team_Wiki");
        assert_eq!(server_key("plugin:dev-mobile:mobile"), "plugin_dev-mobile_mobile");
        assert_eq!(server_key("obsidian"), "obsidian");
    }

    #[test]
    fn read_tools_are_told_apart_by_name() {
        assert!(looks_like_read("mcp__x__getJiraIssue"));
        assert!(looks_like_read("mcp__x__search_knowledge_base"));
        assert!(looks_like_read("mcp__x__list_people"));
        assert!(!looks_like_read("mcp__x__createJiraIssue"));
        assert!(!looks_like_read("mcp__x__transitionJiraIssue"));
        assert!(!looks_like_read("mcp__x__get_or_create_page"));
    }

    #[test]
    fn init_lists_each_server_with_its_own_tools() {
        let init = serde_json::json!({
            "mcp_servers": [
                {"name": "claude.ai Atlassian", "status": "connected"},
                {"name": "claude.ai Atlassian MCP", "status": "connected"},
                {"name": "trello", "status": "needs-auth"}
            ],
            "tools": ["Read", "mcp__claude_ai_Atlassian__getJiraIssue", "mcp__claude_ai_Atlassian_MCP__search"]
        });
        let servers = servers_from_init(&init);
        assert_eq!(servers[0].tools, ["mcp__claude_ai_Atlassian__getJiraIssue"]);
        assert_eq!(servers[1].tools, ["mcp__claude_ai_Atlassian_MCP__search"]);
        assert!(servers[2].tools.is_empty());
        assert_eq!(servers[2].status, "needs-auth");
    }

    #[test]
    fn the_first_discovery_picks_the_read_tools() {
        let servers = vec![server("Wiki", &["search_knowledge_base", "create_note"])];
        let catalog = merge_discovery(None, servers, "now".into());
        assert_eq!(catalog.enabled, [tool("Wiki", "search_knowledge_base")]);
    }

    #[test]
    fn later_discoveries_keep_the_users_picks_and_leave_new_tools_off() {
        let previous = ToolCatalog {
            servers: vec![server("Wiki", &["search_knowledge_base", "get_person"])],
            enabled: vec![tool("Wiki", "get_person")],
            discovered_at: Some("before".into()),
        };
        let servers = vec![server("Wiki", &["search_knowledge_base", "get_person", "get_team"])];
        let catalog = merge_discovery(Some(&previous), servers, "now".into());
        assert_eq!(catalog.enabled, [tool("Wiki", "get_person")]);
    }

    #[test]
    fn unpicked_tools_and_whole_servers_are_denied() {
        let catalog = ToolCatalog {
            servers: vec![server("Wiki", &["search_knowledge_base", "get_person"]), server("github", &["get_issue"])],
            enabled: vec![tool("Wiki", "search_knowledge_base")],
            discovered_at: Some("now".into()),
        };
        assert_eq!(deny_rules(&catalog), [tool("Wiki", "get_person"), "mcp__github".to_string()]);
    }

    #[test]
    fn without_picked_tools_no_mcp_server_is_loaded_and_pages_are_not_limited() {
        let tools = SessionTools { vault: None, catalog: ToolCatalog::default() };
        let (_, args) = tools.settings_and_args(Path::new("/tmp/s.json"));
        let value_of = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
        assert!(args.contains(&"--strict-mcp-config".to_string()));
        assert_eq!(value_of("--tools").as_deref(), Some("WebSearch,WebFetch"));
        assert_eq!(value_of("--allowedTools").as_deref(), Some("WebSearch,WebFetch"));
        assert_eq!(value_of("--permission-mode").as_deref(), Some("dontAsk"));
    }

    #[test]
    fn picked_tools_are_allowed_and_limit_which_pages_can_be_opened() {
        let catalog = ToolCatalog {
            servers: vec![server("Wiki", &["search_knowledge_base", "get_person"])],
            enabled: vec![tool("Wiki", "search_knowledge_base")],
            discovered_at: Some("now".into()),
        };
        let tools = SessionTools { vault: Some(PathBuf::from("/vault")), catalog };
        let (settings, args) = tools.settings_and_args(Path::new("/tmp/s.json"));
        let value_of = |flag: &str| args.iter().position(|a| a == flag).map(|i| args[i + 1].clone());
        assert!(!args.contains(&"--strict-mcp-config".to_string()));
        assert_eq!(value_of("--tools").as_deref(), Some("Read,Grep,Glob,WebSearch,WebFetch"));
        assert_eq!(
            value_of("--allowedTools"),
            Some(format!("WebSearch,{},{}", FETCH_ALLOWED_WITH_MCP, tool("Wiki", "search_knowledge_base")))
        );
        assert_eq!(value_of("--add-dir").as_deref(), Some("/vault"));
        assert_eq!(settings["disableAllHooks"], true);
        assert_eq!(settings["permissions"]["deny"][0], tool("Wiki", "get_person"));
    }

    #[test]
    fn print_mode_output_gives_the_reply_or_the_error() {
        assert_eq!(reply_from_print_output(r#"{"type":"result","is_error":false,"result":"Resumen"}"#), Ok("Resumen".into()));
        assert_eq!(reply_from_print_output(r#"{"is_error":true,"result":"Not logged in"}"#), Err("Not logged in".into()));
        assert!(reply_from_print_output("Error: something").is_err());
    }

    #[test]
    fn the_open_vault_wins_over_the_last_used() {
        let config = serde_json::json!({"vaults": {
            "a": {"path": "/notes/old", "ts": 9},
            "b": {"path": "/notes/open", "ts": 1, "open": true}
        }});
        assert_eq!(vault_from_obsidian_config(&config), Some(PathBuf::from("/notes/open")));
        let none_open = serde_json::json!({"vaults": {"a": {"path": "/a", "ts": 1}, "b": {"path": "/b", "ts": 5}}});
        assert_eq!(vault_from_obsidian_config(&none_open), Some(PathBuf::from("/b")));
    }
}
