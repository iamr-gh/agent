# Local installation

From the repository root, run:

```sh
./install.sh
```

This builds the current checkout in release mode using the lockfile and cached
Cargo dependencies, then symlinks `~/.local/bin/ag` to `target/release/ag`. Rust
and the sibling `../llm-api` checkout are required. If dependencies are not cached,
run `cargo fetch --locked` with network access first.

The script also refreshes existing `ag` symlinks on PATH and repairs legacy
`agent` symlinks that point to this checkout's release binary. It refuses to
replace regular files or directories. To install links in additional locations:

```sh
./install.sh /usr/local/bin/ag
```

Destination directories must be writable. Keep `~/.local/bin` on PATH; the script
checks that `ag` resolves to this build. Restart running agent processes after
rebuilding. The symlinks depend on this checkout staying in the same location.

## Paste a screenshot in chat

Copy a screenshot to your clipboard, then press **Ctrl+V** in the interactive
`ag` chat. An `[Image]` label appears in the draft. Press **Enter** to send it,
with or without accompanying text. **Ctrl+G** removes the last attachment.
You can also attach images to queued follow-ups while `ag` is working.

Use your terminal's normal paste shortcut (often Ctrl+Shift+V or Cmd+V) for
text. On Linux, image paste needs `wl-paste` (from `wl-clipboard`) on Wayland or
`xclip` on X11. On macOS, it uses the system pasteboard. Clipboard access is
local to the machine running `ag`; it doesn't forward screenshots over SSH.

Drafts accept up to four PNG or JPEG images totaling 2 MiB. Use a model that
accepts images. A draft with attachments goes to the model even if the text
looks like a slash command. Sent images are included in saved sessions and
count toward the context limit.

## Run agents in parallel

Turns in the same directory wait for the active turn to finish rather than fail.
Use **Esc** in interactive chat or **Ctrl+C** to cancel a wait. Independent Git
worktrees can run in parallel. To create one and start a fresh session there:

```sh
git worktree add -b parallel-task ../parallel-task HEAD
(cd ../parallel-task && ag)
```

Choose an unused branch and path. The worktree starts from the committed `HEAD`,
not from uncommitted changes. `ag` never switches the current session or creates
a worktree automatically; an agent can create one through the shell when needed.

## Sign in to Codex

Run `ag login` to sign in with ChatGPT in your browser. If a browser does not
open automatically, open the printed link yourself. After you approve, the browser
returns to a localhost callback; there is no one-time device code to type.

Over SSH, forward the loopback ports to your computer before opening the link:

```sh
ssh -L 1455:127.0.0.1:1455 -L 1457:127.0.0.1:1457 user@host
ag login
```

If forwarding is not available, run `ag login --device-auth` for a one-time code.
That option requires device code authorization in ChatGPT security settings;
managed workspaces may require an administrator to enable it. Neither flow
copies credentials from fx.

Once `ag` reports success, start or restart it. If you set `CODEX_ACCESS_TOKEN`
and `CODEX_ACCOUNT_ID` manually, unset both to use the saved login instead.
