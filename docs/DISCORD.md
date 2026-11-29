# Personal Discord frontend

This optional Python adapter runs on the same Unix machine as `ag`, in the repository containing this document. The terminal CLI and worker share the session runner and workspace lease. Only Discord user **383714960498229250** can start sessions, send prompts, cancel, or approve tools. This is a personal-server integration, not a multi-tenant service.

## Setup

1. Create a Discord application/bot, enable Message Content Intent, and invite it with the `bot` and `applications.commands` scopes. Grant View Channels, Send Messages, Send Messages in Threads, Create Public Threads, Read Message History, Add Reactions, and Attach Files. Do not grant Administrator.
2. Put `DISCORD_BOT_TOKEN=...` (without quotes) in `~/.config/agent/discord.env`. Keep the directory mode 700 and file mode 600. Never commit the token. Use the bot token, not a Discord user account token.
3. Build `cargo build --release --locked --offline` from the repository root. Model authentication is the same as the CLI (`AGENT_PROVIDER`, `AGENT_MODEL`, provider keys or the private Codex profile). The adapter does not load other variables from `discord.env`.
4. Install Python 3.12+ and create a private virtual environment:

   ```sh
   python3 -m venv ~/.local/share/agent-discord-venv
   ~/.local/share/agent-discord-venv/bin/python -m pip install -r integrations/discord/requirements.txt
   ```

   On Debian/Ubuntu, creating a venv normally requires `python3-venv`. If unavailable, create it with `--without-pip` and use the official PyPA `pip.pyz` bootstrap inside that environment instead. No global Python packages are needed.
5. Start from the repository root:

   ```sh
   ~/.local/share/agent-discord-venv/bin/python integrations/discord/bot.py
   ```

Keep the process running; it does not install an automatic startup service. Global slash commands may take time to appear in Discord. Stop with Ctrl-C. The token is read only at startup, is not logged, and is excluded from worker environments.

## Use

- In a server text channel, start a message with the bot's actual `@agent` mention followed by your prompt, e.g. `@agent Describe this project`. This uses the default workspace, **automatic tool approvals**, and **50 model calls per prompt**. Use `/agent prompt:Describe this project` if you want to choose a different workspace or override settings, e.g. `auto_approve:false` or `max_turns:10` (allowed range: 1–100). Existing threads keep their saved limits.
- The bot creates a public thread from your mention message, or from its request summary for `/agent`. The first new message inside the thread contains the full prompt, attached as `prompt.txt` if it exceeds Discord's message limit. Reply in that thread to continue; only text is submitted (attachments are not ingested). Each reply gets a fresh model-call budget. At the cap, work stops without another inference request; completed changes and context remain, and the bot reports the limit rather than a generic error.
- Auto mode permits every shell command and file change with full local account privileges, just like the CLI's `--yes`. **The cap counts model calls, not individual tool calls, runtime, money, or changes.** Each model response can contain multiple tool calls; a cap is not a security boundary.
- Use `/agent_settings auto_approve:true max_turns:25` inside an existing agent thread to change its policy for subsequent prompts, or set `auto_approve:false` for buttons. Settings persist across restarts and can only be changed by the owner while the thread is idle. Threads created before this feature stay in manual mode until you explicitly change them.
- In manual mode, file writes/edits and every shell command require a fresh Approve/Deny decision. Review the complete `approval.json` attachment before approving. Buttons are owner-only, single-use, and expire after two minutes; timeout denies the action.
- Replies sent while a turn is active or waiting for a checkout queue in arrival order in that thread. Each starts a separate turn with the latest saved context; replies don't interrupt or merge into the active prompt. `/agent_status` shows the current state, number of later replies queued in the thread, and workspace. While waiting for a checkout, it also shows the current checkout queue position and which Discord thread holds it (including its state).
- `/agent_stop` cancels the active or checkout-queued turn and clears waiting replies in the current thread only. Already completed effects are not rolled back. Worker errors also clear the thread's queue; resend any replies you still want to run.
- `/agent workspace:/absolute/path` selects an existing local directory (default: this repository). The selection persists per thread. The bot can run worker processes concurrently in separate directories or Git worktrees. Only one active turn owns a checkout at a time, including while waiting for a model reply or manual approval. If another thread holds it, the bot posts a queue notice and starts the turn automatically in first-in, first-out order among threads' head turns. During a Codex usage pause, the turn keeps its session but releases the checkout; once ready, it joins the same queue before retrying. This queue is local to one bot process. If a terminal agent or another bot process holds the shared lease, the worker waits until it can acquire it; `/agent_stop` can cancel that wait. No worktree is created automatically. To run in parallel, [create a separate worktree](INSTALL.md#run-agents-in-parallel) and select its absolute path.
- Terminal and worker turns share a cooperative, cross-process directory-inode lease. Aliases of the same directory conflict; nested directories are separate lock domains. This does not prevent external editors or tools from changing files, and it does not protect unrelated directories touched by shell commands.
- A temporary ⏳ marks the message being processed (the opener for `/agent`); waiting messages aren't marked. The bot tries to remove its reaction when the turn ends or is cancelled. Missing permissions or failed reaction requests don't stop the turn. There are no routine start or completion posts, and follow-up answers use Discord's reply link without pinging the author. Approvals, quota notices, limits, cancellations, and errors still appear in the thread. Replies are conversational; for project work they include relevant changes, checks, and blockers rather than tool-by-tool narration. Intermediate tool-step commentary, raw tool output, and reasoning are not posted. Full context/tool results remain in the local saved session. Long final answers are split into consecutive messages, preferring line breaks when possible. Only the first message links back to the prompt; mention generation is disabled. Answers and approval arguments can still expose repository secrets, so use only private, trusted channels.

Thread-to-session mappings and received Discord event IDs persist in `~/.agent/discord/state.sqlite3`; model context uses the existing private saved sessions under `$AGENT_HOME/sessions`. Restart the bot and reply in the same thread to resume. A crashed or cancelled turn is never automatically retried, and saved tools are never replayed. Events received while offline are not backfilled. Deduplication prevents duplicate received prompts but is not an exactly-once guarantee across crashes.

## Deploying Discord bot changes

After updating the bot files, run `/agent_reload` in the server as the owner. The bot stops accepting new prompts, finishes active turns and already-queued replies, then replaces its process using the same Python interpreter and launch arguments. It reconnects with the updated code; keep using the same threads. Resend any prompts you sent during the drain or while the bot was offline.

Approvals, `/agent_status`, and `/agent_stop` still work during the drain. There is no deadline: a long-running turn or a Codex quota pause can delay the reload. If you don't want to wait for a particular thread, use `/agent_stop` there. This is a graceful restart, not a live code swap; unexpected disconnects still cancel work, and if the updated code fails to start, fix it and start the bot manually.

If the currently running bot predates `/agent_reload`, wait until it is idle and restart it once to register the command. For changes only to the Rust worker, rebuild `target/release/ag`; each new turn launches that binary, so the bot itself does not need to restart.

## Boundaries and limitations

`ag --worker` (legacy alias: `--discord-worker`) is a frontend-neutral JSON-lines subprocess entry point: the adapter supplies a prompt/session, optional presentation instructions, and the owner-selected `auto_approve`/`max_turns` policy on stdin, receives session/answer/approval/tool/tool_finished/limit/done events on stdout, and returns an explicit boolean for each manual approval. Presentation instructions are applied to inference copies, not persisted into new core sessions. `src/runner.rs` shares authentication, session construction, and leased turn execution with the terminal; `integrations/discord/runner.py` owns submit/status/cancel/event routing and subprocess cleanup without depending on Discord. Missing policy fields default to manual mode and 25 calls; malformed fields or limits outside 1–100 fail before tools run. Permissions are never inferred from model output or loaded from saved model context. Each turn has an isolated process and reuses the same engine, tools, credential discovery, and session checkpoints, with a 4 MiB serialized context limit. Only the final complete answer is sent to Discord, not intermediate tool-step commentary or reasoning. The terminal CLI is unchanged.

The queue is in memory: a disconnect cancels active work, discards waiting replies, and invalidates pending approval. Queued replies do not survive a restart. Process cleanup first sends SIGINT and denies any waiting approval; after five seconds it kills an unresponsive worker. Interrupted snapshots retain recovery warnings, not automatic retries. Detached shell jobs may survive cancellation, as with the CLI. Each worker's stderr is retained in a new mode-600 `~/.agent/discord/worker-<thread>-<random>.log` file (including empty logs for successful turns). On worker failure, Discord reports the exit code and local log path, never raw diagnostics. Inspect that private file and saved context before retrying; errors are not necessarily credential failures. These logs may contain sensitive provider details: do not upload them or commit them. Logs have no automatic rotation.

**This is not a sandbox.** Shell tools run with the local account's full privileges and can access files outside the workspace, including the token file if explicitly commanded. Prefer a restricted OS account/container before broader use. The allowlist is fixed in `integrations/discord/bot.py`; this implementation does not restrict a particular server ID, so don't invite it to untrusted servers. No automatic startup, automatic worktree provisioning, session import command, or file upload support is installed. Workspace selection is owner-only and unsandboxed; choose independent worktrees for parallel repository edits. The lease covers model/tool turns and automatic compaction, not standalone terminal commands such as `/compact`.

## Shared runner verification

- `cargo fmt --check`: passed.
- `cargo test --locked --offline`: 92 passed, 2 ignored.
- `cargo clippy --locked --offline --all-targets -- -D warnings`: blocked by the existing `useless_format` in `tests/unit/frontend.rs:71` and `unnecessary_mut_passed` in `tests/unit/cancellation.rs:87`; production-only Clippy passed.
- `cargo build --release --locked --offline`: passed; local symlink and help verified.
- Python unittest discovery below: 22 passed, including parallel independent workspaces, conflict rejection, targeted cancellation, reservation release, status authorization, and saved worker cwd.
- Locks are cooperative, not a sandbox. Live approval buttons and concurrent Discord conversations still require owner-driven testing.

## Verification

```sh
cargo fmt --check
cargo test --locked --offline
cargo clippy --locked --offline --all-targets -- -D warnings
cargo build --release --locked --offline
~/.local/share/agent-discord-venv/bin/python -m unittest discover -s integrations/discord -p 'test_*.py' -v
```

Python tests use synthetic credentials and mocked Discord/worker objects. They cover private token storage, token environment stripping, owner authorization, expired/single-use approvals, durable event deduplication, session mapping, cancellation/disconnect, and failure reporting. They make no network/model calls; a real Discord conversation and tool approval still need a live smoke test.

### Initial local verification

- `cargo fmt --check`: passed.
- `cargo test --locked --offline`: 53 passed, 8 failed in terminal cancellation tests with PTY `Input/output error` at `tests/unit/cancellation.rs:166`. These test files were not changed by this integration.
- `cargo test --locked --offline discord::`: passed (1 test).
- `cargo test --locked --offline -- --skip tests::cancellation`: passed (49 tests).
- `cargo clippy --locked --offline --all-targets -- -D warnings`: blocked by existing `useless_format` in `tests/unit/frontend.rs:71` and `unnecessary_mut_passed` in `tests/unit/cancellation.rs:87`.
- `cargo clippy --locked --offline --bin ag -- -D warnings`: passed.
- `cargo build --release --locked --offline`: passed; local `~/.local/bin/ag` symlink refreshed and `ag --help` verified.
- `~/.local/share/agent-discord-venv/bin/python -m unittest discover -s integrations/discord -p 'test_*.py' -v`: passed (12 tests).
- Live startup authenticated and registered commands, but the Gateway rejected Message Content Intent (`PrivilegedIntentsRequired`). Enable that intent for the application corresponding to the installed token, save, then restart. No model requests or live tool effects were tested. No bot process is left running.
- A subsequent production Clippy recheck was blocked by concurrent, unrelated edits to `src/ui/input.rs` (undefined `editor`, `escape`, and `pending` variables). The successful release build above predates those edits; no changes to that file are included in the Discord integration.

### Bounded auto-approval verification

- `cargo fmt --check`: passed.
- `cargo test --locked --offline discord::`: 3 passed (strict manual grants, validated policy, and automatic shell execution stopping at the exact model-call cap).
- `cargo test --locked --offline`: 74 passed, 1 live metadata test ignored. The earlier PTY failures above no longer occur with the current working tree.
- `cargo clippy --locked --offline --all-targets -- -D warnings`: still blocked by the same two unrelated test-code warnings listed above.
- `cargo clippy --locked --offline --bin ag -- -D warnings`: passed.
- `cargo build --release --locked --offline`: passed; local executable symlink refreshed and help checked.
- `~/.local/share/agent-discord-venv/bin/python -m unittest discover -s integrations/discord -p 'test_*.py' -v`: 17 passed, including persistent policy settings, owner checks, old-database migration, bounded protocol, and corrupt-policy rejection.
- Live worker smoke test: automatic mode executed only `printf DISCORD_AUTO_OK`, stopped at a one-model-call cap, emitted no approval prompt, and retained a successful tool result in an inactive saved session. The Discord connection and a live model response were also verified after the intent was enabled. Approval buttons and the new slash settings still need an owner-driven Discord interaction test.
