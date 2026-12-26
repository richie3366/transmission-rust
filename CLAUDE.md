# CLAUDE.md

Rust port of Transmission. `REFERENCE.md` names the C++ commit that defines correct behaviour.
`DIFFERENCES.md` lists every deliberate change from it.

## Rules

- `transmission/` is read-only.
- Never run a build or test against a real Transmission config folder. Use temporary copies.
- Files in the config folder must stay readable and writable by the C++ version.
- `unsafe` is denied by default. A crate that needs it opts in and explains each block.
- Input from the network or from files must never cause a panic.
- Do not add dependencies licensed only under Apache-2.0. `cargo deny check` enforces this.

## Checks

Run these on macOS, and the tests also with `tools/linux/run.sh`. Windows code is checked with
`cargo clippy --target x86_64-pc-windows-msvc`.

    cargo nextest run --workspace
    cargo test --workspace --doc
    cargo clippy --workspace --all-targets -- -D warnings
    cargo fmt --all --check
    cargo deny check

## Code comments

Comments justify the current state of the code. Write them for a reader who sees only this
version of the file. Do not mention earlier versions, reviews or conversations.
Put the conclusion first, one idea per line, next to the line it governs.

## Commit messages

Conventional Commits (`type: short description`), about 50 characters for the subject and
72 for body lines. The subject covers everything in the commit. The body says why.

## Pushing

Do not push or open a pull request until a person has reviewed the changes and approved that push.
