//! `usage` reads every line of every transcript, on several threads. A few
//! allocations per line add up to millions, and the threads then wait for each
//! other in the allocator. Its own test binary: it replaces the global
//! allocator and changes `HOME`.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::Path;

thread_local!(static ALLOCATIONS: Cell<usize> = const { Cell::new(0) });

struct Counting;

// SAFETY: every call goes to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATIONS.set(ALLOCATIONS.get() + 1);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const CLAUDE: &str = concat!(
    r#"{"parentUuid":"a","isSidechain":false,"userType":"external","cwd":"/home/u/p","sessionId":"s","version":"2.1.0","gitBranch":"main","type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]},"uuid":"b","timestamp":"2099-01-01T00:00:00Z"}"#,
    "\n",
    r#"{"parentUuid":"b","isSidechain":false,"userType":"external","cwd":"/home/u/p","sessionId":"s","version":"2.1.0","gitBranch":"main","message":{"model":"m","id":"i","type":"message","role":"assistant","content":[{"type":"tool_use","id":"t","name":"Bash","input":{"command":"ls"}}],"usage":{"input_tokens":1}},"type":"assistant","uuid":"c","timestamp":"2099-01-01T00:00:00Z"}"#,
    "\n",
);
const CODEX: &str = concat!(
    r#"{"timestamp":"2099-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s","cwd":"/home/u/p"}}"#,
    "\n",
);
const CODEX_LINES: &str = concat!(
    r#"{"timestamp":"2099-01-01T00:00:00Z","type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"ok"}}"#,
    "\n",
    r#"{"timestamp":"2099-01-01T00:00:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}"#,
    "\n",
);

/// Allocations of `usage` over one transcript. One file is read on this thread.
fn allocations(home: &Path, agent: &str, file: &str, content: &str) -> usize {
    let path = home.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, content).unwrap();
    let before = ALLOCATIONS.get();
    let report = muster::usage::report(
        30,
        &home.join("config"),
        &home.join("state"),
        Some(agent),
        u64::MAX,
        None,
    );
    let count = ALLOCATIONS.get() - before;
    assert_eq!(report.unwrap()["sources"][0]["malformed_lines"], 0);
    count
}

#[test]
fn a_transcript_line_costs_almost_no_allocations() {
    let home = tempfile::TempDir::new().unwrap();
    std::env::set_var("HOME", home.path());
    for (agent, file, head, lines) in [
        ("claude", ".claude/projects/p/s.jsonl", "", CLAUDE),
        ("codex", ".codex/sessions/s.jsonl", CODEX, CODEX_LINES),
    ] {
        let run = |n| {
            let content = format!("{head}{}", lines.repeat(n));
            allocations(home.path(), agent, file, &content)
        };
        // The difference leaves out what a run costs whatever the length.
        let per_line = (run(300) - run(100)) as f64 / (200 * lines.lines().count()) as f64;
        // serde_json takes one buffer for a line with nested values it skips.
        assert!(per_line <= 2.0, "{agent}: {per_line} allocations per line");
    }
}
