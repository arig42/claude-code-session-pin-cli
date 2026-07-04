---
description: Bookmark the CURRENT Claude session into ccpin (fast capture from chat)
allowed-tools: Bash(ccpin:*)
argument-hint: "[name]"
---

# Bookmark this session

Save the **current** Claude Code session to your `ccpin` bookmarks so you can
resume it later by name/index — without quitting first. The session uuid is
taken from `$CLAUDE_CODE_SESSION_ID` (valid inside this chat's shell), so no
detection or prompt is needed.

## Input

**Args:** $ARGUMENTS

- Optional bookmark name. If omitted, the CLI uses the session's current name
  (its latest `aiTitle`); if Claude hasn't titled the session yet, your generated
  `--fallback` slug is used instead.

## Execution

1. Devise a concise, descriptive **kebab-case** slug for THIS session (about 3–6
   words, lowercase, hyphen-separated) from the conversation so far — e.g.
   `myr-2026-self-assessment`, `fix-kafka-cdc-schema`. Used only as a fallback
   when the session has no `aiTitle` yet.
2. Write a concise **recap** of THIS session — 1–3 sentences covering what was
   done, the current state, and the obvious next step. Keep it a single plain-text
   paragraph with **no literal double-quote characters** (they would break the shell
   argument below).
3. Run exactly this, replacing `<fallback>` with the slug and `<recap>` with the
   recap, and relay the output verbatim:

```bash
ccpin insert "$ARGUMENTS" "$CLAUDE_CODE_SESSION_ID" --fallback "<fallback>" --recap "<recap>" -y
```

- `-y` skips the interactive confirm (the uuid is already exact).
- Name precedence: `$ARGUMENTS` (if you typed one) > the session's current
  `aiTitle` > your `<fallback>` > the frozen session slug. Any spaces in the stored
  name become `-`.
- `--recap` is stored on the bookmark and shown when the session is later selected
  (it is not shown in `list`). Re-inserting without `--recap` clears a prior recap.

## Output

Report the printed `bookmarked <name> … / uuid / cwd` lines (a `recap: saved` line
confirms the recap was stored). Tell the user they can later run `ccpin list` and
`ccpin select <name>` to resume it — `select` also prints the recap.
If a line starting with `ccpin:` appears (an error), surface it and stop.
