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
