# ccpin

**Pin Claude Code sessions by name and resume them later.** A small, fast Rust CLI
plus a `/ccpin` slash command for capturing the current chat from inside Claude Code.

When you quit a Claude Code session (`:q`), Claude prints `claude --resume <uuid>` and
then it scrolls away; transcripts are also pruned after ~30 days. `ccpin` captures the
session you just quit (uuid + Claude's own name, read off disk — no terminal scraping),
keeps a curated, named list that outlives retention, and reprints the resume command on
demand.

```text
$ ccpin                       # bookmarks for the current repo (cwd)
#1   add-oauth-login       "claude --resume a1b2c3d4-…"  [260115-1420]  ~/code/acme-web

$ ccpin -a                    # -a / --all: bookmarks across every repo
#1   add-oauth-login       "claude --resume a1b2c3d4-…"  [260115-1420]  ~/code/acme-web
#2   fix-payment-webhook   "claude --resume b2c3d4e5-…"  [260114-0930]  ~/code/billing-api

$ ccpin 1                     # select #1: print the resume cmd + copy to clipboard
recap: Added Google OAuth login and verified the token exchange end-to-end. Next: refresh-token rotation.
cd -- '/Users/you/code/acme-web' && claude --resume a1b2c3d4-1111-4abc-8def-000000000001
(copied to clipboard)
```

*(All names, paths, and uuids in this README are illustrative.)*

## Requirements

- **macOS or Linux.** The tool shells out to a clipboard helper (`pbcopy` on macOS;
  `wl-copy` / `xclip` / `xsel` on Linux) and `lsof` (running-vs-quit ranking), reads
  `/dev/tty` for prompts, and resets `SIGPIPE`. `lsof` is optional; the clipboard helper
  is only used by `select`, and if none is present the "(copied)" line is simply skipped.
  Windows is unsupported.
- **The `claude` CLI on `PATH`** — a runtime dependency: `select --run` execs
  `claude --resume …`, and every bookmark reprints a `claude --resume <uuid>` command.
- The tool reads `~/.claude/history.jsonl` and `~/.claude/projects/**`, so it only makes
  sense on a machine that actually runs Claude Code.
- **Rust / Cargo 1.89+** — build-time only (std file locking landed in 1.89). A single
  binary results; no Rust needed at runtime.

## Install

```bash
cargo install --path .              # or, once published: cargo install ccpin
```

`cargo install` drops the binary in `~/.cargo/bin`; make sure that directory is on your
`PATH`. Then invoke the tool as `ccpin` (`ccpin`, `ccpin 1`, `ccpin ls .`, …).

### Slash command

Copy the slash command into Claude's commands directory so `/ccpin` works from inside a
live chat:

```bash
cp commands/ccpin.md ~/.claude/commands/ccpin.md
```

> Prefer **copy** over a symlink. A symlink into a build/checkout directory silently
> breaks if you later move or delete the source.

## Command reference

| Command | Aliases | What it does |
|---|---|---|
| `insert [name\|slug=NAME] [uuid] [-y] [--pick] [--fallback NAME] [--recap TEXT]` | `add`, `pin` | Bookmark a session (auto-detects the one you just quit when no uuid given). |
| `list [-a] [offset \| . \| ~/path]` | `ls` | Bookmarks for the current repo (10/page); `list -a` spans every repo, `list 10` (#11+), `list .` / `list ~/path` (by repo). |
| `select <N\|name> [--run]` | `sel`, `use` | Print the resume command and copy it to the clipboard; `--run` execs it. |
| `history [-a] [--N] [count \| . \| ~/path]` | `hist` | Browse the current repo's Claude sessions (default 20; `--100`; `history -a` spans every repo; `.` / `~/path` by repo). |
| `delete <spec…> \| --all [-y]` | `rm`, `del`¹ | Remove bookmarks (indices, names, ranges, or all). |
| `rename <N\|name> <new>` | `mv` | Relabel a bookmark. |

¹ `rm` is a visible alias; `del` works but is hidden from `--help`.

### Default dispatch (shortcuts)

- `ccpin` (no args) → `list` (current repo).
- `ccpin -a` / `ccpin --all` → `list -a` (every repo).
- `ccpin <id>` → `select <id>` (e.g. `ccpin 1` resumes bookmark #1).
- `ccpin <name>` → `select <name>`.
- `ccpin .` / `ccpin ~/path` → `list .` / `list ~/path` (a bare path lists that repo).
- Anything else starting with a known verb or a flag is parsed normally.

### Bookmark name precedence

What `insert` *stores*, highest priority first:

1. inline edit typed at the confirm prompt (`e`);
2. an explicit name you pass (`insert my-name` or `insert slug=my-name`);
3. the session's latest `aiTitle` (its current UI name);
4. `--fallback NAME` (used only if there is no `aiTitle` yet — the slash command supplies one);
5. the frozen session slug (`<task>-<adjective>-<animal>`);
6. the first user prompt, slugified;
7. `session-<uuid8>`.

> The interactive picker/confirm *display* uses a shorter order: `aiTitle` → slug →
> first prompt → `session-<uuid8>` — with **no** `--fallback` slot. The 7-level list
> above is specifically the stored-name logic.

Whatever name wins, it is stored **spaceless**: any run of whitespace becomes a single
`-`. Case and other characters are preserved, so `insert "My API Spike"` stores
`My-API-Spike` (auto-derived names are already lowercase slugs).

### Removing bookmarks

`rm` takes indices, names, and ranges, comma- or space-separated, resolved against one
snapshot of the list:

```bash
ccpin rm 1,2,3                    # indices
ccpin rm bm-old api-spike         # names
ccpin rm 6-7                      # dash range, inclusive
ccpin rm '[>5<8]'                 # 5 < i < 8  -> 6,7
ccpin rm '[>21]'                  # i > 21     -> 22..end
ccpin rm '[<8]'                   # i < 8      -> 1..7
ccpin rm --all                    # wipe all (confirms; add -y to skip)
```

**Quote bracket ranges** — `[`, `>`, `<` are shell metacharacters. `rm` / `--all` affect
**only your bookmarks**, never Claude's own history shown by `history`.

## How it works (no terminal scraping)

It reads facts off disk rather than scraping the terminal (Warp has no scrollback API;
you may not be in tmux):

- `~/.claude/history.jsonl` maps `sessionId → {project, timestamp, display}` with the
  **literal** cwd — no lossy path-encoding guesswork.
- A session's transcript `~/.claude/projects/<enc>/<uuid>.jsonl` is located by filename
  (`<uuid>.jsonl`), sidestepping path encoding.
- **`slug` vs `aiTitle`:** `slug` is frozen at session start (first occurrence wins);
  `aiTitle` updates as Claude re-titles the session (last occurrence wins) — the latest
  `aiTitle` is the name shown in Claude's UI, so bookmark names prefer it.
- `lsof` tests whether a live process holds a transcript open, so `insert` can prefer
  the newest **not-running** session (the one you just quit vs a still-open tab).
- `$CLAUDE_CODE_SESSION_ID` exists only **inside** Claude's shell. The shell-level
  `insert` (after `:q`) therefore never relies on it and auto-detects instead; the slash
  command, which runs inside Claude, uses it directly.

## Storage

`${XDG_DATA_HOME:-~/.local/share}/ccpin/bookmarks.jsonl` — one JSON object per line:

```json
{"name":"…","uuid":"…","cwd":"…","slug":"…","first_prompt":"…","ts":0,"inserted_at":0,"recap":"…"}
```

`recap` is optional and omitted when unset; rows written by older versions (no `recap`
key) load unchanged. Writes are atomic (temp file + `rename`) under an exclusive file
lock (`.lock` in the same directory, via std `File::lock`). Records are de-duplicated by
`uuid` and kept sorted newest-first by `inserted_at`.

### Recap

Each bookmark can carry a free-text **recap** — a short paragraph describing what the
session was about. It is populated by the `/ccpin` slash command from inside a live
Claude session (Claude writes it from the conversation), and it is:

- **hidden in `list`** (too long for a one-line row),
- **shown by `select`** (printed to stderr, so `select`'s stdout stays a pure,
  pipe-safe command),
- **replaced on every insert** — re-bookmarking the same session without `--recap`
  clears any earlier recap.

You can also set one directly: `ccpin insert <name> <uuid> --recap "…" -y`.

## Slash-command usage (from inside a live chat)

`/ccpin [name]` bookmarks the **current** session. The uuid comes from
`$CLAUDE_CODE_SESSION_ID`, so no detection or prompt is needed. With no name, Claude
generates a kebab-case `--fallback` slug from the conversation, so the bookmark is
meaningful even before the session has an `aiTitle`. Under the hood it runs:

```bash
ccpin insert "$ARGUMENTS" "$CLAUDE_CODE_SESSION_ID" --fallback "<generated-slug>" --recap "<recap>" -y
```

Later, resume from any shell: `ccpin` to list, `ccpin <N|name>` (or
`ccpin select <N|name> --run`) to resume.

## Known quirks

- **Numeric bookmark names are shadowed by index lookup.** `select`/`rename`/`delete`
  try an index first, so a bookmark literally named `2` can't be reached by name — use
  its position instead.
- **A bookmark named after a subcommand needs `select` spelled out.** `ccpin list` runs
  the `list` command; to select a bookmark named `list`, use `ccpin select list`.
- **`--<digits>` preprocessing applies to every subcommand.** `history --100` is the
  intended use; `list --10` reaches clap as `--num 10` and errors out harmlessly.
- **`aiTitle` values with escaped quotes may be truncated** when read from the transcript
  — harmless, since the name is slugified anyway.
- **Non-interactive stdin defaults to accept.** If `/dev/tty` can't be opened (e.g. in a
  pipeline), the confirm prompt defaults to *yes*. Fine for scripting.

## License

MIT © 2026 KenSHi
