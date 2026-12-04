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
    let panic_path = path.clone();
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
            .open(&panic_path)
        {
            let _ = file.write_all(record.as_bytes());
        }
        // Never stdout (ACP frames) and never `eprintln!`: a failed stderr write inside a panic
        // hook would panic again and abort.
        let _ = writeln!(std::io::stderr(), "[acp] panic in {component}: {info}");
    }));
    // A stack overflow cannot run the panic hook at all: Windows raises a structured exception
    // and terminates the process. The filter below is the only trace such a death can leave
    // (`0xC00000FD`), which is what tells it apart from "the client closed the pipe".
    #[cfg(windows)]
    unhandled::install(&path);
}

/// Records structured exceptions that kill the process without a Rust panic.
#[cfg(windows)]
mod unhandled {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    /// `EXCEPTION_RECORD` (winnt.h): the prefix this module reads.
    #[repr(C)]
    struct ExceptionRecord {
        code: u32,
        flags: u32,
        record: *mut ExceptionRecord,
        address: *mut core::ffi::c_void,
        number_parameters: u32,
        information: [usize; 15],
    }

    #[repr(C)]
    struct ExceptionPointers {
        exception_record: *mut ExceptionRecord,
        context_record: *mut core::ffi::c_void,
    }

    type TopLevelFilter = unsafe extern "system" fn(*const ExceptionPointers) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(filter: Option<TopLevelFilter>) -> Option<TopLevelFilter>;
    }

    static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

    unsafe extern "system" fn filter(info: *const ExceptionPointers) -> i32 {
        let code = if info.is_null() || (*info).exception_record.is_null() {
            0u32
        } else {
            (*(*info).exception_record).code
        };
        if let Some(path) = LOG_PATH.get() {
            // A stack overflow leaves no usable stack, so this write may fail; the process is
            // terminating either way, and a successful write is the whole point.
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(file, "[unhandled-exception] code=0x{code:08X}");
            }
        }
        let _ = writeln!(std::io::stderr(), "[acp] unhandled exception 0x{code:08X}");
        // Keep the previous handler (WER): this filter only adds the record.
        0
    }

    pub fn install(path: &Path) {
        let _ = LOG_PATH.set(path.to_path_buf());
        // SAFETY: the filter has the documented `LPTOP_LEVEL_EXCEPTION_FILTER` signature and
        // only writes to a file and stderr.
        unsafe {
            SetUnhandledExceptionFilter(Some(filter));
        }
    }
}
