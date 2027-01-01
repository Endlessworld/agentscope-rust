//! Tests for the memory tools (memory_save / memory_get / memory_search).
use std::sync::Arc;

use agentscope_core::agent::RuntimeContext;
use agentscope_core::message::JsonMap;
use agentscope_core::tool::{Tool, ToolExecutionContext};

use agentscope_harness::agent::workspace::NamespaceFactory;
use agentscope_harness::filesystem::remote::store::InMemoryStore;
use agentscope_harness::filesystem::{
    BaseStore, Filesystem, LocalFilesystem, NamespaceFactory as StoreNamespace, RemoteFilesystem,
};
use agentscope_harness::{
    IsolationScope, MemoryGetTool, MemorySaveTool, MemorySearchTool, WorkspaceManager,
};

/// The store-side namespace rule of the default `User` isolation scope.
struct UserStoreNamespace;

impl StoreNamespace for UserStoreNamespace {
    fn get_namespace(&self, ctx: &RuntimeContext) -> Vec<String> {
        IsolationScope::User.namespace(ctx.user_id(), ctx.session_id())
    }
}

fn str_arg(v: &str) -> serde_json::Value {
    serde_json::Value::String(v.to_string())
}

fn tool_args(pairs: &[(&str, serde_json::Value)]) -> JsonMap {
    let mut m = JsonMap::new();
    for (k, v) in pairs {
        m.insert((*k).to_string(), v.clone());
    }
    m
}

/// The runtime map the agent funnel attaches to a tool call for this caller.
fn ctx_for(user: Option<&str>, session: Option<&str>) -> ToolExecutionContext {
    let mut runtime = JsonMap::new();
    if let Some(user) = user {
        runtime.insert("userId".to_string(), str_arg(user));
    }
    if let Some(session) = session {
        runtime.insert("sessionId".to_string(), str_arg(session));
    }
    ToolExecutionContext {
        runtime,
        ..Default::default()
    }
}

async fn run_in(tool: &dyn Tool, args: JsonMap, ctx: ToolExecutionContext) -> String {
    let block = tool.call(args, ctx).await.expect("call ok");
    block.text_content()
}

async fn run(tool: &dyn Tool, args: JsonMap) -> String {
    let block = tool
        .call(args, ToolExecutionContext::default())
        .await
        .expect("call ok");
    block.text_content()
}

fn make_workspace(tag: &str) -> (std::path::PathBuf, Arc<WorkspaceManager>) {
    let dir = std::env::temp_dir().join(format!("as_mem_test_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::new(dir.clone()));
    let wm = Arc::new(WorkspaceManager::with_fs(dir.clone(), Some(fs)));
    (dir, wm)
}

/// `memory_save` appends to MEMORY.md AND today's daily ledger, mirroring Java.
#[tokio::test]
async fn memory_save_writes_memory_md_and_daily_ledger() {
    let (dir, wm) = make_workspace("save");
    let save = MemorySaveTool::new(Arc::clone(&wm));

    let out = run(
        &save,
        tool_args(&[(
            "content",
            str_arg("- User prefers dark mode\n- Project deadline is 2026-07-01"),
        )]),
    )
    .await;
    assert_eq!(out, "Saved 2 memories to MEMORY.md");

    let memory_md = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap();
    assert!(
        memory_md.contains("User prefers dark mode"),
        "got: {memory_md}"
    );
    assert!(memory_md.contains("Project deadline is 2026-07-01"));

    // Daily ledger: memory/YYYY-MM-DD.md
    let today = chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string();
    let daily_path = dir.join("memory").join(format!("{today}.md"));
    let daily = std::fs::read_to_string(&daily_path).unwrap();
    assert!(daily.contains("## Memory Save"), "got: {daily}");
    assert!(daily.contains("User prefers dark mode"));

    // Second save appends rather than overwrites.
    let out2 = run(&save, tool_args(&[("content", str_arg("- Likes tea"))])).await;
    assert_eq!(out2, "Saved 1 memory to MEMORY.md");
    let memory_md2 = std::fs::read_to_string(dir.join("MEMORY.md")).unwrap();
    assert!(memory_md2.contains("User prefers dark mode"));
    assert!(memory_md2.contains("Likes tea"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// `memory_get` returns only the requested 1-based line range, `N|line` formatted.
#[tokio::test]
async fn memory_get_reads_line_range() {
    let (dir, wm) = make_workspace("get");
    let save = MemorySaveTool::new(Arc::clone(&wm));
    let get = MemoryGetTool::new(Arc::clone(&wm));

    run(
        &save,
        tool_args(&[("content", str_arg("- alpha\n- beta\n- gamma"))]),
    )
    .await;

    // MEMORY.md content is "\n- alpha\n- beta\n- gamma\n" → lines: ["", "- alpha", "- beta", "- gamma", ""]
    let out = run(
        &get,
        tool_args(&[
            ("path", str_arg("MEMORY.md")),
            ("startLine", serde_json::json!(2)),
            ("endLine", serde_json::json!(4)),
        ]),
    )
    .await;
    assert_eq!(out, "2|- alpha\n3|- beta\n4|- gamma\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn memory_get_reports_a_start_line_past_eof_with_the_file_length() {
    let (dir, wm) = make_workspace("get_past_eof");
    let save = MemorySaveTool::new(Arc::clone(&wm));
    let get = MemoryGetTool::new(Arc::clone(&wm));

    run(&save, tool_args(&[("content", str_arg("- alpha"))])).await;

    // A startLine past the end states the real length so the model can retry in range.
    let out = run(
        &get,
        tool_args(&[
            ("path", str_arg("MEMORY.md")),
            ("startLine", serde_json::json!(395)),
            ("endLine", serde_json::json!(400)),
        ]),
    )
    .await;
    assert!(
        out.contains("startLine 395 exceeds file length"),
        "got: {out}"
    );
    assert!(out.contains("retry with startLine <="), "got: {out}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn memory_get_reports_missing_file_and_traversal() {
    let (dir, wm) = make_workspace("get_err");
    let get = MemoryGetTool::new(Arc::clone(&wm));

    let missing = run(
        &get,
        tool_args(&[
            ("path", str_arg("nope.md")),
            ("startLine", serde_json::json!(1)),
            ("endLine", serde_json::json!(2)),
        ]),
    )
    .await;
    assert!(missing.contains("file not found"), "got: {missing}");

    let traversal = run(
        &get,
        tool_args(&[
            ("path", str_arg("../secret.md")),
            ("startLine", serde_json::json!(1)),
            ("endLine", serde_json::json!(2)),
        ]),
    )
    .await;
    assert!(
        traversal.contains("path must be a relative path inside the memory namespace"),
        "got: {traversal}"
    );

    // Leading whitespace must not smuggle a `..` segment past the check (Java
    // `requireSafeRelativePath` trims before validating).
    let padded = run(
        &get,
        tool_args(&[
            ("path", str_arg("  ../secret.md")),
            ("startLine", serde_json::json!(1)),
            ("endLine", serde_json::json!(2)),
        ]),
    )
    .await;
    assert!(
        padded.contains("path must be a relative path inside the memory namespace"),
        "got: {padded}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `memory_search` is case-insensitive substring search over MEMORY.md + memory/*.md.
#[tokio::test]
async fn memory_search_finds_across_memory_files() {
    let (dir, wm) = make_workspace("search");
    let save = MemorySaveTool::new(Arc::clone(&wm));
    let search = MemorySearchTool::new(Arc::clone(&wm));

    run(
        &save,
        tool_args(&[("content", str_arg("- alpha\n- beta\n- gamma"))]),
    )
    .await;

    let found = run(&search, tool_args(&[("query", str_arg("BETA"))])).await;
    assert!(
        found.contains("Source: MEMORY.md#3: - beta"),
        "got: {found}"
    );
    assert!(found.starts_with("Found "), "got: {found}");

    let none = run(
        &search,
        tool_args(&[("query", str_arg("zzz-no-such-term"))]),
    )
    .await;
    assert_eq!(none, "No matching memories found for: zzz-no-such-term");

    let empty = run(&search, tool_args(&[("query", str_arg("  "))])).await;
    assert_eq!(empty, "No query provided");

    let _ = std::fs::remove_dir_all(&dir);
}

/// The caller's identity in the tool call's runtime map drives the memory namespace: a
/// sibling never sees another user's saved memory, and the caller reads back its own.
#[tokio::test]
async fn memory_tools_anchor_on_the_callers_namespace() {
    let dir = std::env::temp_dir().join(format!("as_mem_ns_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store: Arc<dyn BaseStore> = Arc::new(InMemoryStore::new());
    let fs: Arc<dyn Filesystem> =
        Arc::new(RemoteFilesystem::new(store, Arc::new(UserStoreNamespace)));
    let factory: Arc<dyn NamespaceFactory> = Arc::new(IsolationScope::User);
    let wm = Arc::new(WorkspaceManager::with_namespace(
        dir.clone(),
        Some(fs),
        Some(factory),
    ));
    let save = MemorySaveTool::new(Arc::clone(&wm));
    let get = MemoryGetTool::new(Arc::clone(&wm));
    let search = MemorySearchTool::new(Arc::clone(&wm));
    let alice = ctx_for(Some("alice"), None);
    let bob = ctx_for(Some("bob"), None);

    let saved = run_in(
        &save,
        tool_args(&[("content", str_arg("- alice prefers tea"))]),
        alice.clone(),
    )
    .await;
    assert_eq!(saved, "Saved 1 memory to MEMORY.md");

    let alice_get = run_in(
        &get,
        tool_args(&[
            ("path", str_arg("MEMORY.md")),
            ("startLine", serde_json::json!(1)),
            ("endLine", serde_json::json!(2)),
        ]),
        alice.clone(),
    )
    .await;
    assert!(alice_get.contains("alice prefers tea"), "got: {alice_get}");

    // Bob's namespace holds nothing: a sibling's memory must not leak through the root.
    let bob_get = run_in(
        &get,
        tool_args(&[
            ("path", str_arg("MEMORY.md")),
            ("startLine", serde_json::json!(1)),
            ("endLine", serde_json::json!(2)),
        ]),
        bob.clone(),
    )
    .await;
    assert!(bob_get.contains("file not found"), "got: {bob_get}");

    let alice_search = run_in(
        &search,
        tool_args(&[("query", str_arg("prefers tea"))]),
        alice,
    )
    .await;
    assert!(
        alice_search.contains("Source: MEMORY.md#"),
        "got: {alice_search}"
    );
    let bob_search = run_in(
        &search,
        tool_args(&[("query", str_arg("prefers tea"))]),
        bob,
    )
    .await;
    assert_eq!(bob_search, "No matching memories found for: prefers tea");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Every identity field the agent funnel publishes reaches the namespace factory: a
/// session-scoped agent and the agent id itself are not dropped on the way to the tool.
#[tokio::test]
async fn memory_tools_forward_the_whole_call_identity_to_the_namespace() {
    struct RecordingNamespace {
        seen: std::sync::Mutex<Vec<RuntimeContext>>,
    }
    impl NamespaceFactory for RecordingNamespace {
        fn get_namespace(&self, ctx: &RuntimeContext) -> Vec<String> {
            self.seen.lock().unwrap().push(ctx.clone());
            ctx.agent_id()
                .map(|id| vec![id.to_string()])
                .unwrap_or_default()
        }
    }

    let dir = std::env::temp_dir().join(format!("as_mem_ns_id_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let fs: Arc<dyn Filesystem> = Arc::new(LocalFilesystem::new(dir.clone()));
    let factory = Arc::new(RecordingNamespace {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let wm = Arc::new(WorkspaceManager::with_namespace(
        dir.clone(),
        Some(fs),
        Some(factory.clone() as Arc<dyn NamespaceFactory>),
    ));
    let get = MemoryGetTool::new(Arc::clone(&wm));

    let mut ctx = ctx_for(Some("alice"), Some("s1"));
    ctx.runtime
        .insert("agentId".to_string(), str_arg("agent-x"));
    // The local filesystem copy is empty, so the read falls back to the workspace namespace
    // and consults the factory with the identity rebuilt from the tool call's runtime map.
    run_in(
        &get,
        tool_args(&[
            ("path", str_arg("MEMORY.md")),
            ("startLine", serde_json::json!(1)),
            ("endLine", serde_json::json!(1)),
        ]),
        ctx,
    )
    .await;

    let seen = factory.seen.lock().unwrap();
    assert!(
        !seen.is_empty(),
        "the namespace factory was never consulted"
    );
    assert!(seen.iter().all(|rc| rc.user_id() == Some("alice")
        && rc.session_id() == Some("s1")
        && rc.agent_id() == Some("agent-x")));
    let _ = std::fs::remove_dir_all(&dir);
}
#[tokio::test]
async fn memory_search_caps_results_and_truncates_previews() {
    let (dir, wm) = make_workspace("search_cap");
    let search = MemorySearchTool::new(Arc::clone(&wm));

    let padding = "x".repeat(400);
    let mut body = String::new();
    for i in 0..50 {
        body.push_str(&format!("- needle {i} {padding}\n"));
    }
    std::fs::write(dir.join("MEMORY.md"), body).unwrap();

    let out = run(&search, tool_args(&[("query", str_arg("needle"))])).await;
    assert!(out.starts_with("Found 50 matches"), "got: {out}");
    assert_eq!(
        out.matches("Source: MEMORY.md#").count(),
        30,
        "the default cap is 30 results, not one per matching line"
    );
    assert!(out.contains("maxResults"), "got: {out}");
    let longest = out.lines().map(|l| l.chars().count()).max().unwrap_or(0);
    assert!(
        longest <= "Source: MEMORY.md#50: ".chars().count() + 200 + 3,
        "a preview line must be truncated to 200 chars, got {longest}"
    );

    let five = run(
        &search,
        tool_args(&[
            ("query", str_arg("needle")),
            ("maxResults", serde_json::json!(5)),
        ]),
    )
    .await;
    assert_eq!(five.matches("Source: MEMORY.md#").count(), 5);

    // An oversized `maxResults` is capped at 200; all 50 matches still fit.
    let capped = run(
        &search,
        tool_args(&[
            ("query", str_arg("needle")),
            ("maxResults", serde_json::json!(1000)),
        ]),
    )
    .await;
    assert_eq!(capped.matches("Source: MEMORY.md#").count(), 50);

    let _ = std::fs::remove_dir_all(&dir);
}
