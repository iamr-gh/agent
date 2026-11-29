//! Terminal frontend. Escaping, styling, prompts and input stay out of the engine.
mod cli;
mod cockpit;
mod image;
mod input;
mod live;
mod picker;
use crate::engine::{Frontend, check_interrupt, limited};
#[cfg(test)]
pub(crate) use cli::chat;
pub(crate) use cli::run;
use llm_api::Result;
use serde_json::Value;
use std::io::{self, IsTerminal};
use std::time::Duration;

// Escape terminal control sequences from models, files, and commands, including OSC/CSI.
pub(crate) fn display(value: &str) -> String {
    value
        .chars()
        .flat_map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                c.escape_default().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

pub(crate) struct TerminalFrontend {
    pub(crate) verbose: bool,
}

impl Frontend for TerminalFrontend {
    fn approve(&self, name: &str, args: &Value) -> Result<()> {
        live::suspend(|| {
            // Approval always exposes the full proposed effect, even in compact mode.
            eprintln!("\n{} {}", display(name), display(&args.to_string()));
            if !io::stdin().is_terminal() {
                return Err(
                    "approval requires a terminal; omit --ask or pass --yes to allow automatically"
                        .into(),
                );
            }
            let answer = input::read_line("Allow with full user privileges? [y/N] ")?;
            check_interrupt()?;
            if answer.trim() != "y" {
                return Err("denied by user".into());
            }
            Ok(())
        })
    }

    fn tool_started(&self, number: usize, name: &str, args: &Value) {
        tool_activity(&tool_start(number, name, args, self.verbose));
    }

    fn tool_finished(&self, _: usize, name: &str, output: &str, is_error: bool, _: Duration) {
        if let Some(summary) = tool_end(name, output, is_error, self.verbose) {
            tool_activity(&summary);
        }
    }

    fn diagnostic(&self, message: &str) {
        let _ = live::output(&format!("skills: {}\n", display(message)), true);
    }

    fn quota_status(&self, state: &str, message: &str) -> Result<()> {
        let (label, footer) = match state {
            "quota_paused" => (
                "CODEX USAGE EXHAUSTED — WAITING",
                Some("CODEX USAGE EXHAUSTED · Waiting · Esc: interrupt"),
            ),
            "quota_retrying" => (
                "CHECKING CODEX USAGE",
                Some("CODEX USAGE · Checking recovery · Esc: interrupt"),
            ),
            "quota_resumed" => ("CODEX USAGE RESTORED", None),
            _ => ("CODEX LOGIN REQUIRED", None),
        };
        let notice = styled(
            label,
            Style::Status,
            styles_enabled(io::stderr().is_terminal()),
        );
        live::quota_notice(&format!("\n[{notice}] {}\n\n", display(message)), footer)?;
        Ok(())
    }
}

pub fn styles_enabled(terminal: bool) -> bool {
    terminal && std::env::var_os("NO_COLOR").is_none()
}

#[derive(Clone, Copy)]
pub enum Style {
    Input,
    Tool,
    Status,
}

/// Wrap already-escaped text, resetting every fragment to avoid style leakage.
pub fn styled(text: &str, style: Style, enabled: bool) -> String {
    if !enabled {
        return text.into();
    }
    let code = match style {
        Style::Input => "0;36",
        Style::Tool => "0;33",
        Style::Status => "1;33",
    };
    format!("\x1b[{code}m{text}\x1b[0m")
}

fn tool_start(number: usize, name: &str, args: &Value, verbose: bool) -> String {
    if verbose {
        format!(
            "[{number}] {} {}",
            display(name),
            display(&args.to_string())
        )
    } else {
        label(name, args)
    }
}

fn tool_end(name: &str, output: &str, is_error: bool, verbose: bool) -> Option<String> {
    if verbose {
        Some(display(&limited(output)))
    } else {
        outcome(name, output, is_error)
    }
}

/// Replay presentation only, using the same renderers as live output. Native
/// replay and tool metadata are never dumped or executed. Elapsed times are not saved.
fn render_history(messages: &[llm_api::Message], color: bool, verbose: bool) -> String {
    let mut output = String::new();
    let mut calls = std::collections::HashMap::new();
    let mut number = 0;
    for message in messages {
        let mut stream = StreamDisplay::new(color);
        for block in &message.content {
            match block["type"].as_str() {
                Some("text" | "reasoning") if message.role == "assistant" => {
                    output.push_str(&stream.delta(&serde_json::json!({
                        "type": if block["type"] == "reasoning" { "reasoning_delta" } else { "text_delta" },
                        "delta": block["text"],
                    })));
                }
                Some("text" | "image") => {
                    let text = if block["type"] == "image" {
                        "[Image]"
                    } else {
                        block["text"].as_str().unwrap_or("")
                    };
                    output.push_str(&stream.finish());
                    output.push('\n');
                    output.push_str(&styled(
                        &format!("> {}", display(text)),
                        Style::Input,
                        color,
                    ));
                    output.push('\n');
                    number = 0;
                }
                Some("tool_call") => {
                    output.push_str(&stream.finish());
                    number += 1;
                    let name = block["name"].as_str().unwrap_or("unknown");
                    calls.insert(block["id"].as_str().unwrap_or(""), name);
                    output.push_str(&styled(
                        &tool_start(number, name, &block["arguments"], verbose),
                        Style::Tool,
                        color,
                    ));
                    output.push('\n');
                }
                Some("tool_result") => {
                    output.push_str(&stream.finish());
                    let name = calls
                        .get(block["id"].as_str().unwrap_or(""))
                        .copied()
                        .unwrap_or("unknown");
                    let raw = &block["output"];
                    let text = raw
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| raw.to_string());
                    if let Some(summary) = tool_end(
                        name,
                        &text,
                        block["is_error"].as_bool().unwrap_or(false),
                        verbose,
                    ) {
                        output.push_str(&styled(&summary, Style::Tool, color));
                        output.push('\n');
                    }
                }
                _ => {} // Opaque/unsupported blocks are not terminal output.
            }
        }
        output.push_str(&stream.finish());
    }
    output
}

pub fn tool_activity(text: &str) {
    let _ = live::output(
        &format!(
            "{}\n",
            styled(
                text,
                Style::Tool,
                styles_enabled(io::stderr().is_terminal())
            )
        ),
        true,
    );
}

fn short(value: &str, width: usize) -> String {
    let safe = display(value).replace('\n', "\\n").replace('\t', "\\t");
    let mut chars = safe.chars();
    let head: String = chars.by_ref().take(width).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn label(name: &str, args: &Value) -> String {
    let (action, key) = match name {
        "read_file" => ("Reading", "path"),
        "edit_file" => ("Editing", "path"),
        "write_file" => ("Writing", "path"),
        "shell" => ("Running", "command"),
        "load_skill" => ("Loading skill", "name"),
        _ => return short(name, 90),
    };
    format!("{action} {}", short(args[key].as_str().unwrap_or("?"), 90))
}

fn preview(value: &str) -> Option<String> {
    let mut lines = value.lines().map(str::trim).filter(|line| !line.is_empty());
    let mut head = short(lines.next()?, 80);
    if lines.next().is_some() && !head.ends_with('…') {
        head.push('…');
    }
    Some(head)
}

fn outcome(name: &str, output: &str, is_error: bool) -> Option<String> {
    if is_error {
        return Some(match preview(output) {
            Some(detail) => format!("Failed: {detail}"),
            None => "Failed".into(),
        });
    }
    if name != "shell" {
        return None;
    }
    // Shell returns a structured result even for nonzero exits and timeouts.
    let (status, streams) = output.strip_prefix("status: ")?.split_once("\nstdout:\n")?;
    if status == "exit status: 0" {
        return None;
    }
    let (stdout, stderr) = streams.split_once("\nstderr:\n").unwrap_or((streams, ""));
    let status = short(status, 80);
    Some(match preview(stderr).or_else(|| preview(stdout)) {
        Some(detail) => format!("Failed: {status} · {detail}"),
        None => format!("Failed: {status}"),
    })
}

/// Stream plain output; buffer each terminal role for Markdown parsing.
/// Flush buffered text even on cancellation/errors, without changing the transcript.
pub struct StreamDisplay {
    styled: bool,
    reasoning: Option<bool>,
    pending: String,
}

impl StreamDisplay {
    pub fn new(styled: bool) -> Self {
        Self {
            styled,
            reasoning: None,
            pending: String::new(),
        }
    }

    pub fn delta(&mut self, event: &Value) -> String {
        let reasoning = match event["type"].as_str() {
            Some("reasoning_delta") => true,
            Some("text_delta") => false,
            _ => return String::new(),
        };
        let text = event["delta"].as_str().unwrap_or("");
        if text.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        if self.reasoning != Some(reasoning) {
            out.push_str(&self.flush_pending());
            if self.reasoning.is_some() {
                out.push_str("\n\n");
            }
            // Plain output needs a label; styled reasoning is already distinct.
            if reasoning && !self.styled {
                out.push_str("Thinking:\n");
            }
        }
        self.reasoning = Some(reasoning);
        if self.styled {
            self.pending.push_str(text);
        } else {
            out.push_str(&display(text));
        }
        out
    }

    fn flush_pending(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let safe = display(&std::mem::take(&mut self.pending));
        let mut skin = termimad::MadSkin::default();
        if self.reasoning == Some(true) {
            skin.set_fg(termimad::crossterm::style::Color::DarkMagenta);
        }
        skin.term_text(&safe).to_string()
    }

    pub fn finish(&mut self) -> String {
        let mut out = self.flush_pending();
        if self.reasoning.take().is_some() && !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restored_history_uses_live_renderers_without_dumping_metadata() {
        let messages = vec![
            crate::engine::text("user", "**question**\u{1b}[31m".into()),
            llm_api::Message {
                role: "assistant".into(),
                content: vec![
                    json!({"type":"reasoning", "text":"Consider **carefully**"}),
                    json!({"type":"text", "text":"A **bold** answer"}),
                    json!({"type":"tool_call", "id":"shell-id", "name":"shell", "arguments":{"command":"git status"}}),
                    json!({"type":"tool_call", "id":"hidden-id", "name":"read_file", "arguments":{"path":"a.rs"}}),
                ],
                replay: Some(json!({"secret":"opaque-replay"})),
            },
            llm_api::Message {
                role: "user".into(),
                content: vec![
                    json!({"type":"tool_result", "id":"shell-id", "output":"status: exit status: 0\nstdout:\nshell-body\nstderr:\n", "is_error":false}),
                    json!({"type":"tool_result", "id":"hidden-id", "output":"file-body", "is_error":false}),
                ],
                replay: None,
            },
        ];
        for color in [false, true] {
            let rendered = render_history(&messages, color, false);
            let mut stream = StreamDisplay::new(color);
            let expected = stream
                .delta(&json!({"type":"reasoning_delta", "delta":"Consider **carefully**"}))
                + &stream.delta(&json!({"type":"text_delta", "delta":"A **bold** answer"}))
                + &stream.finish();
            assert!(rendered.contains(&expected));
            assert!(rendered.contains(&styled("> **question**\\u{1b}[31m", Style::Input, color)));
            assert!(
                rendered.ends_with(&format!("{}\n", styled("Reading a.rs", Style::Tool, color)))
            );
            assert_eq!(rendered.matches("Running git status").count(), 1);
            for hidden in [
                "hidden-id",
                "shell-id",
                "opaque-replay",
                "file-body",
                "shell-body",
                "tool_call",
                "tool_result",
                "\u{1b}[31m",
            ] {
                assert!(!rendered.contains(hidden), "{hidden}: {rendered}");
            }
            assert!(render_history(&messages, color, true).contains("file-body"));
        }
    }

    #[test]
    fn roles_have_distinct_styles_and_plain_output_is_unchanged() {
        let styles = [Style::Input, Style::Tool];
        let codes = ["0;36", "0;33"];
        for (style, code) in styles.into_iter().zip(codes) {
            assert_eq!(
                styled("text", style, true),
                format!("\x1b[{code}mtext\x1b[0m")
            );
            assert_eq!(styled("text", style, false), "text");
        }
        assert!(!styles_enabled(false));
        assert_eq!(styles_enabled(true), std::env::var_os("NO_COLOR").is_none());
    }

    #[test]
    fn reasoning_streams_separately_from_answers() {
        let mut stream = StreamDisplay::new(false);
        assert_eq!(
            stream.delta(&json!({"type":"reasoning_delta","delta":"First"})),
            "Thinking:\nFirst"
        );
        assert_eq!(
            stream.delta(&json!({"type":"reasoning_delta","delta":" step"})),
            " step"
        );
        assert_eq!(
            stream.delta(&json!({"type":"tool_call_delta","delta":"hidden"})),
            ""
        );
        assert_eq!(
            stream.delta(&json!({"type":"text_delta","delta":"Answer"})),
            "\n\nAnswer"
        );
        assert_eq!(stream.finish(), "\n");
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn reasoning_markdown_is_colored_without_forced_italics_and_flushes_on_role_change() {
        let mut stream = StreamDisplay::new(true);
        assert_eq!(stream.finish(), "");
        for text in ["plain **bo", "ld**\u{1b}[0m"] {
            assert_eq!(
                stream.delta(&json!({"type":"reasoning_delta","delta":text})),
                ""
            );
        }
        let reasoning = stream.delta(&json!({"type":"text_delta","delta":"Answer"}));
        assert!(reasoning.contains("plain "));
        assert!(reasoning.contains("bold"));
        assert!(!reasoning.contains("**"));
        assert!(reasoning.contains("\\u{1b}[0m"));
        assert!(reasoning.contains("\x1b[38;5;5m"), "{reasoning:?}");
        assert!(!reasoning.contains("\x1b[3m"));
        let answer = stream.delta(&json!({"type":"reasoning_delta","delta":"*italic*"}));
        assert!(answer.contains("Answer"));
        assert!(!answer.contains("\x1b[38;5;5m"));
        let final_reasoning = stream.finish();
        assert!(final_reasoning.contains("italic"));
        assert!(!final_reasoning.contains("*italic*"));
        assert!(final_reasoning.contains("\x1b[3m"));
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn terminal_answers_render_markdown_across_chunks_and_finish_once() {
        let mut stream = StreamDisplay::new(true);
        let markdown = "*italic* **bold**\n\n| A | B |\n|---|---|\n| one | two |\n\n```rust\nlet x = 1;\n```\n";
        for part in markdown.chars() {
            assert_eq!(
                stream.delta(&json!({"type":"text_delta","delta":part.to_string()})),
                ""
            );
        }
        let rendered = stream.finish();
        for text in ["italic", "bold", "one", "two", "let x = 1;"] {
            assert!(rendered.contains(text), "missing {text}: {rendered:?}");
        }
        assert!(!rendered.contains("**bold**"));
        assert!(!rendered.contains("```"));
        assert!(rendered.contains('\x1b'));
        assert_eq!(stream.finish(), "");
    }

    #[test]
    fn buffered_answers_escape_controls_and_preserve_plain_markdown() {
        let raw = "**bold**\u{1b}[31m\r";
        let mut plain = StreamDisplay::new(false);
        assert_eq!(
            plain.delta(&json!({"type":"text_delta","delta":raw})),
            display(raw)
        );
        let mut terminal = StreamDisplay::new(true);
        terminal.delta(&json!({"type":"reasoning_delta","delta":"Thinking"}));
        let reasoning = terminal.delta(&json!({"type":"text_delta","delta":raw}));
        assert!(reasoning.contains("Thinking"));
        assert!(reasoning.ends_with("\n\n"));
        let rendered = terminal.finish();
        assert!(rendered.contains("\\u{1b}[31m\\r"));
        assert!(!rendered.contains("\u{1b}[31m"));
        assert_eq!(terminal.finish(), "");
    }

    #[test]
    fn labels_are_short_safe_and_hide_file_bodies() {
        assert_eq!(
            label(
                "edit_file",
                &json!({"path":"a.rs", "new_string":"secret body"})
            ),
            "Editing a.rs"
        );
        assert_eq!(
            label(
                "read_file",
                &json!({"path":"a.rs", "start_line":5, "line_count":2})
            ),
            "Reading a.rs"
        );
        let command = label(
            "shell",
            &json!({"command":format!("\u{1b}[31m\n{}", "🦀".repeat(200))}),
        );
        assert!(!command.contains('\u{1b}'));
        assert!(!command.contains('\n'));
        assert!(command.ends_with('…'));
        assert!(command.chars().count() < 110);
    }

    #[test]
    fn compact_shell_results_only_show_failures() {
        let output = "status: exit status: 1\nstdout:\none\ntwo\nstderr:\nfailed\n";
        assert_eq!(
            tool_end("shell", output, false, false).as_deref(),
            Some("Failed: exit status: 1 · failed")
        );
        let success = "status: exit status: 0\nstdout:\nhello\n\nstderr:\nwarning\n";
        assert_eq!(tool_end("shell", success, false, false), None);
        assert_eq!(
            tool_end("shell", success, false, true).as_deref(),
            Some(success)
        );
        let timeout = "status: timeout (killed)\nstdout:\n\nstderr:\n";
        assert_eq!(
            tool_end("shell", timeout, false, false).as_deref(),
            Some("Failed: timeout (killed)")
        );
    }

    #[test]
    fn file_tools_only_show_a_result_on_failure_in_compact_mode() {
        for name in ["read_file", "write_file", "edit_file"] {
            assert_eq!(outcome(name, "result", false), None);
            assert_eq!(
                outcome(name, "denied by user\nmore details", true).as_deref(),
                Some("Failed: denied by user…")
            );
        }
    }
}
