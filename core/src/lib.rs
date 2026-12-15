//! Jarvis Core - Orchestrator, tools, memory, and IPC

pub mod apps;
pub mod cancel;
pub mod changes;
pub mod config;
pub mod confirm;
pub mod context;
pub mod conversation;
pub mod daemon;
pub mod drives;
pub mod egress;
pub mod embed;
pub mod error;
pub mod eval;
pub mod facts;
pub mod ipc;
pub mod lane;
pub mod mcp;
pub mod memory;
pub mod model;
pub mod modes;
pub mod openai;
pub mod orchestrator;
pub mod permissions;
pub mod planner;
pub mod preview;
pub mod provider;
pub mod recall;
pub mod router;
pub mod sandbox;
pub mod taint;
pub mod tools;
pub mod turn_report;
pub mod undo;
pub mod verify;

pub fn init_tracing() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "jarvis_core=info,jarvis_cli=info".into()),
        )
        .init();
}

/// Initialise tracing that writes to a file instead of stdout.
///
/// The daemon detaches from the terminal, so stdout is not a usable log
/// sink. This gives the daemon a durable log for debugging agent turns.
pub fn init_tracing_to_file(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "jarvis_core=info,jarvis_cli=info".into()),
        )
        .with_ansi(false)
        .with_writer(move || file.try_clone().expect("log file clone"))
        .init();
    Ok(())
}
