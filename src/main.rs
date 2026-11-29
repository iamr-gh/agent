mod auth;
mod compaction;
mod engine;
mod models;
mod runner;
mod session;
mod skills;
mod tool_history;
mod ui;
#[path = "discord.rs"]
mod worker;

use engine::{INTERRUPTED, Workspace, check_interrupt};
use llm_api::Result;
use std::sync::atomic::Ordering;

extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}
fn install_interrupt_handler() {
    // SAFETY: handler only sets a lock-free atomic flag and never calls Rust I/O.
    unsafe {
        libc::signal(libc::SIGINT, interrupt as *const () as libc::sighandler_t);
    }
}
fn main() {
    install_interrupt_handler();
    let mut args = std::env::args_os().skip(1);
    let result = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("--worker" | "--discord-worker") => worker::run(),
        Some("login" | "--login") => match args.next().as_deref() {
            None => auth::login(false),
            Some(arg) if arg == "--device-auth" && args.next().is_none() => auth::login(true),
            Some(arg) if matches!(arg.to_str(), Some("-h" | "--help")) && args.next().is_none() => {
                println!(
                    "Usage: ag login [--device-auth]\nSign in to Codex in your browser. Use --device-auth for a one-time code instead."
                );
                Ok(())
            }
            _ => Err("usage: ag login [--device-auth]".into()),
        },
        _ => ui::run(),
    };
    if let Err(error) = result {
        eprintln!("ag: {}", ui::display(&error.to_string()));
        std::process::exit(
            if INTERRUPTED.load(Ordering::Relaxed) || error.is::<llm_api::Cancelled>() {
                130
            } else {
                1
            },
        );
    }
}

#[cfg(test)]
use {
    engine::{OUTPUT_LIMIT, atomic_write, limited, shell, text, tools, turn},
    llm_api::{Client, Message, Provider, Request, Response},
    serde_json::{Value, json},
    std::{
        fs::{self, File},
        io::{self, IsTerminal, Read, Write},
        os::fd::AsRawFd,
        path::{Path, PathBuf},
        process::{Command, Stdio},
        thread,
        time::{Duration, Instant},
    },
    ui::{chat, display},
};
#[cfg(test)]
#[path = "../tests/unit/mod.rs"]
mod tests;
