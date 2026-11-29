# Session cockpit

Run `ag --tui` as the account that owns the sessions, on the server or in an SSH terminal (`ssh -t host '~/.local/bin/ag --tui'`). The cockpit is read-only. On wide terminals it shows list and transcript side by side; on narrow terminals, `Enter` opens the transcript and `Esc` returns to the list.

| Key | Action |
| --- | --- |
| `1` | **Inbox**: observed approvals, login and usage blockers, running and queued work. Unobserved is not idle. |
| `2`, then `←` / `→` | **Themes**: browse overlapping suggestions. Each theme shows the keywords that matched retained user messages. |
| `3` | **History**: all readable snapshots and mapped Discord threads, newest saved snapshots first. Snapshot age is not live activity. |
| `/`, then `Enter` | Search History, case-insensitively. All terms must appear in one message or across the conversation metadata. The preview jumps to the first matching message. `Esc` clears the applied search from the History list. |
| `↑` / `↓` or `k` / `j` | Move between conversations or scroll when the transcript has focus. |
| `Enter` / `Tab`, `PgUp` / `PgDn`, `g` / `G` | Toggle transcript focus, page, or jump to the start/end of the focused pane. |
| `?`, `q` | Help, quit. |

The cockpit reads owner-private snapshots under `${AGENT_HOME:-$HOME/.agent}/sessions` and the local Discord thread registry when present. History shows retained user/assistant text, not full Discord logs, tool calls, or tool results. Compaction backups can appear as separate saved entries; not every snapshot can be attributed to Discord. Themes are keyword suggestions, not embeddings or manual tags. Nothing is moved, deleted, sent off-host by the cockpit, or added to model context.

Live status requires the updated Discord adapter. It writes a private, atomic heartbeat about every two seconds with connection state, the session directory, and per-thread status/queue counts. A missing, disconnected, mismatched, or six-second-old heartbeat cannot establish live state. The cockpit cannot approve, send, resume, or interrupt a turn. It does not change Discord's disconnect behavior. A native local client, web/mobile handoff, and shared server-owned execution are future work; see [Agent interfaces](AGENT_INTERFACES.md).
