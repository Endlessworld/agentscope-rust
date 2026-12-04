//! Panic forensics for the ACP binaries.
//!
//! The agent speaks JSON-RPC on stdio, so nothing may be written to stdout here. The release
//! profile builds with `panic = "abort"`, which turns any panic into a silent process death:
//! the client only sees the connection go away (a gateway in front of the model records the
//! in-flight request as 499) and the parent turn waits forever, because the `catch_unwind` in
//! `coding_agent` cannot report a panic that aborts. This hook makes such a crash observable:
//! the panic message and a backtrace are appended to the same file the tracing subscriber
//! writes, and one line goes to stderr.

use std::io::Write;
use std::path::PathBuf;

/// Log file shared with [`crate::acp_harness_agent`]'s tracing subscriber.
const LOG_FILE: &str = "acp-agent.log";

/// Directory for the agent's log files.
///
/// Prefers `AGENTSCOPE_LOG_DIR` (stable across launch directories) and falls back to
/// `<cwd>/.agentscope/log`, exactly like the tracing subscriber, so a crash and the trail
/// leading up to it end up in one place.
pub fn log_dir() -> PathBuf {
    std::env::var_os("AGENTSCOPE_LOG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("../../../.."))
                .join(".agentscope")
                .join("log")
        })
}

/// Installs the panic hook for the process named `component`.
///
/// Call once, as early as possible in `main`; a later call replaces an earlier hook.
pub fn install(component: &'static str) {
    let dir = log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(LOG_FILE);
    std::panic::set_hook(Box::new(move |info| {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_millis())
            .unwrap_or(0);
        let record = format!(
            "[{millis}] PANIC in {component}: {info}\n{}\n",
            std::backtrace::Backtrace::force_capture()
        );
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = file.write_all(record.as_bytes());
        }
        // Never stdout (ACP frames) and never `eprintln!`: a failed stderr write inside a panic
        // hook would panic again and abort.
        let _ = writeln!(std::io::stderr(), "[acp] panic in {component}: {info}");
    }));
}
