# Repository workflow

Keep changes small, preserve unrelated work, and inspect applicable instructions before editing.

## Documentation

The root `README.md` is human-written and human-maintained. Do not edit it or update it with each change. Structural or architectural updates may be documented in `docs/` instead.

## Verify and install

After code changes, run from the repository root:

```sh
cargo fmt --check
cargo test --locked --offline
cargo clippy --locked --offline --all-targets -- -D warnings
cargo build --release --locked --offline
```

After a successful release build, refresh the local executable symlink:

```sh
mkdir -p "$HOME/.local/bin"
ln -sfn "$PWD/target/release/ag" "$HOME/.local/bin/ag"
"$HOME/.local/bin/ag" --help
command -v ag
ls -l "$HOME/.local/bin/ag"
```

Inspect the destination before relinking. If it is an existing non-symlink file or directory, ask before replacing it. Verify that `ag` on PATH resolves to the intended installation. A running agent process must be restarted to use the rebuilt executable.

## Commits and delivery

For every task that changes this repository, verify the changes, make a focused commit, and push it to the branch's configured upstream before handing off, unless the user asks otherwise. Use a descriptive commit message and leave unrelated changes out. Never force-push without explicit approval.

Report the commit, exact checks and outcomes, build/relink status, and any blockers. Do not claim a command succeeded without tool evidence.
