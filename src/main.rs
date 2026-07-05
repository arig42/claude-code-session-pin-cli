//! ccpin — pin (bookmark) Claude Code sessions by name and resume them.
//!
//! Claude prints `claude --resume <uuid>` on quit; those uuids scroll away. This
//! tool captures the session you just quit (uuid + Claude's own slug, detected
//! off disk — no terminal scraping), keeps a curated named list that outlives the
//! ~30-day transcript retention, and reprints the resume command on demand.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{Local, TimeZone};
use clap::{Parser, Subcommand};
use regex::Regex;
use serde::{Deserialize, Serialize};

// --------------------------------------------------------------------------- //
// Lazily-compiled regexes (compiled once, on first use)
// --------------------------------------------------------------------------- //
static CMD_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?command-[^>]*>").unwrap());
static SLUG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""slug"\s*:\s*"([^"]*)""#).unwrap());
static AI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""aiTitle"\s*:\s*"([^"]*)""#).unwrap());
static BRACKET_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\[(?:>(\d+))?(?:<(\d+))?\]$").unwrap());
static DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+)-(\d+)$").unwrap());
static DIGIT_FLAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--(\d+)$").unwrap());

// --------------------------------------------------------------------------- //
// CLI
// --------------------------------------------------------------------------- //
#[derive(Parser)]
#[command(
    name = "ccpin",
    about = "Pin Claude Code sessions by name and resume them",
    version
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Bookmark a session (auto-detects the one you just quit when no uuid given)
    #[command(visible_aliases = ["add", "pin"])]
    Insert {
        /// Bookmark name, or `slug=<name>` (defaults to Claude's session slug)
        name: Option<String>,
        /// Explicit session uuid (else auto-detected; order-independent)
        uuid: Option<String>,
        /// Skip the confirm/pick prompt (accept top candidate)
        #[arg(short = 'y', long = "yes")]
        yes: bool,
        /// Always show the picker menu
        #[arg(long = "pick")]
        pick: bool,
        /// Fallback name, used only if the session has no aiTitle yet
        #[arg(long = "fallback")]
        fallback: Option<String>,
        /// One-paragraph session recap (set by the /ccpin slash command)
        #[arg(long = "recap")]
        recap: Option<String>,
    },
    /// List bookmarks for the current dir (10/page); `-a` for all repos, `list .|~/path` for a repo; alias `ls`
    #[command(visible_alias = "ls")]
    List {
        /// Show bookmarks from every repo (default: current dir only)
        #[arg(short = 'a', long = "all")]
        all: bool,
        /// Offset (number) or a repo path filter (`.`, `~/…`, `/…`)
        arg: Option<String>,
    },
    /// Print a session's resume command (and copy it); --run to exec it
    #[command(visible_aliases = ["sel", "use"])]
    Select {
        key: String,
        #[arg(long = "run")]
        run: bool,
    },
    /// Browse the current dir's Claude sessions (default 20; `--100`; `-a` for all repos; `.|~/path` by repo)
    #[command(visible_alias = "hist")]
    History {
        /// Show sessions from every repo (default: current dir only)
        #[arg(short = 'a', long = "all")]
        all: bool,
        /// How many to show (also accepts `--N`, e.g. `history --100`)
        #[arg(short = 'n', long = "num")]
        num: Option<usize>,
        /// Count (number) or a repo path filter (`.`, `~/…`, `/…`)
        arg: Option<String>,
    },
    /// Remove bookmarks: indices/names, ranges (`6-7`, `'[>5<8]'`, `'[>21]'`), or --all
    #[command(visible_alias = "rm", alias = "del")]
    Delete {
        /// Indices/names/ranges (comma- or space-separated). Quote bracket ranges!
        keys: Vec<String>,
        /// Delete every bookmark
        #[arg(long = "all")]
        all: bool,
        /// Skip the --all confirmation
        #[arg(short = 'y', long = "yes")]
        yes: bool,
    },
    /// Rename a bookmark
    #[command(visible_alias = "mv")]
    Rename { key: String, new: String },
}

// --------------------------------------------------------------------------- //
// Data model
// --------------------------------------------------------------------------- //
#[derive(Serialize, Deserialize, Clone)]
struct Bookmark {
    name: String,
    uuid: String,
    cwd: String,
    slug: String,
    first_prompt: String,
    ts: i64,
    inserted_at: i64,
    /// Free-text session recap, set by the /ccpin slash command. Absent on older
    /// rows (deserializes to None) and omitted from serialized output when None.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recap: Option<String>,
}

#[derive(Deserialize)]
struct HistEntry {
    #[serde(default)]
    display: Option<String>,
    #[serde(default)]
    project: Option<String>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(default)]
    timestamp: Option<i64>,
}

// --------------------------------------------------------------------------- //
// Paths
// --------------------------------------------------------------------------- //
fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}
fn proot() -> PathBuf {
    home().join(".claude/projects")
}
fn history_path() -> PathBuf {
    home().join(".claude/history.jsonl")
}
fn data_dir() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
        .join("ccpin")
}
fn bookmarks_path() -> PathBuf {
    data_dir().join("bookmarks.jsonl")
}
fn lock_path() -> PathBuf {
    data_dir().join(".lock")
}

// --------------------------------------------------------------------------- //
// Errors / exit
// --------------------------------------------------------------------------- //
fn die(msg: &str) -> ! {
    eprintln!("ccpin: {msg}");
    std::process::exit(1);
}
fn usage_err(msg: &str) -> ! {
    eprintln!("ccpin: {msg}");
    std::process::exit(2);
}

// --------------------------------------------------------------------------- //
// Helpers
// --------------------------------------------------------------------------- //
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn fmt_ts(ms: i64) -> String {
    if ms <= 0 {
        return "------".into();
    }
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%y%m%d-%H%M").to_string())
        .unwrap_or_else(|| "------".into())
}

fn is_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (i, c) in b.iter().enumerate() {
        match i {
            8 | 13 | 18 | 23 => {
                if *c != b'-' {
                    return false;
                }
            }
            _ => {
                if !c.is_ascii_hexdigit() {
                    return false;
                }
            }
        }
    }
    true
}

fn slugify(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(lower.len());
    let mut prev_dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
            prev_dash = ch == '-';
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    trimmed.chars().take(80).collect()
}

fn strip_command_tags(s: &str) -> String {
    // remove <command-...> and </command-...> markers from history `display`.
    CMD_TAG_RE.replace_all(s, "").trim().to_string()
}

/// Normalize a user-supplied name into a spaceless handle: collapse each run of
/// whitespace to a single `-` and trim leading/trailing dashes. Case and other
/// characters are preserved (unlike `slugify`).
fn normalize_name(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
        .trim_matches('-')
        .to_string()
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// POSIX single-quote a string so it is safe to paste into a `sh` command line.
/// Wraps in `'…'` and rewrites each embedded `'` as `'\''`. This neutralizes
/// spaces, `$`, backticks, `"`, `\`, and every other metacharacter.
fn sh_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Abbreviate a path's home prefix to `~` for compact display.
fn tilde(path: &str) -> String {
    if path.is_empty() {
        return "?".into();
    }
    let h = home();
    let hs = h.to_string_lossy();
    match path.strip_prefix(hs.as_ref()) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

/// Does this argument look like a path filter (`.`, `~`, `~/…`, `/…`)?
fn is_path_arg(s: &str) -> bool {
    s == "." || s == "~" || s.starts_with("~/") || s.starts_with('/')
}

/// Expand `.`/`~` and normalize (strip trailing slash) for path comparison.
fn expand_path(s: &str) -> String {
    let raw = if s == "." {
        cur_dir()
    } else if s == "~" {
        home().to_string_lossy().to_string()
    } else if let Some(rest) = s.strip_prefix("~/") {
        home().join(rest).to_string_lossy().to_string()
    } else {
        s.to_string()
    };
    norm_path(&raw)
}

/// Strip a trailing slash (but keep root `/`) so path equality is stable.
fn norm_path(p: &str) -> String {
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        "/".into()
    } else {
        t.to_string()
    }
}

// --------------------------------------------------------------------------- //
// Disk reads
// --------------------------------------------------------------------------- //
fn read_history() -> Vec<HistEntry> {
    let path = history_path();
    let f = match File::open(&path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<HistEntry>(&l).ok())
        .collect()
}

/// Locate a transcript file by uuid (filename = uuid; sidesteps path encoding).
fn transcript_for(uuid: &str) -> Option<PathBuf> {
    let fname = format!("{uuid}.jsonl");
    let entries = fs::read_dir(proot()).ok()?;
    for e in entries.flatten() {
        let cand = e.path().join(&fname);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Single pass over the transcript: (first `slug`, latest `aiTitle`).
/// `slug` is frozen at session start; `aiTitle` updates as the session evolves
/// (the last one is the current name shown in Claude's UI).
fn transcript_meta(uuid: &str) -> (Option<String>, Option<String>) {
    let path = match transcript_for(uuid) {
        Some(p) => p,
        None => return (None, None),
    };
    let f = match File::open(path) {
        Ok(f) => f,
        Err(_) => return (None, None),
    };
    let (mut slug, mut ai) = (None, None);
    for line in BufReader::new(f).lines().map_while(Result::ok) {
        if slug.is_none() {
            if let Some(c) = SLUG_RE.captures(&line) {
                slug = Some(c[1].to_string());
            }
        }
        if let Some(c) = AI_RE.captures(&line) {
            ai = Some(c[1].to_string()); // keep overwriting -> last wins
        }
    }
    (slug, ai)
}

/// The session's current name as a slug: latest aiTitle > frozen slug > first prompt.
fn auto_name(uuid: &str, hist: &[HistEntry]) -> String {
    let (slug, ai) = transcript_meta(uuid);
    if let Some(t) = ai {
        let s = slugify(&t);
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(s) = slug {
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(fp) = first_prompt_for(uuid, hist) {
        let s = slugify(&fp);
        if !s.is_empty() {
            return s;
        }
    }
    format!("session-{}", &uuid[..8.min(uuid.len())])
}

/// Earliest user prompt for a uuid (the recognizable label), command-tags stripped.
fn first_prompt_for(uuid: &str, hist: &[HistEntry]) -> Option<String> {
    hist.iter()
        .filter(|e| e.session_id.as_deref() == Some(uuid))
        .filter(|e| e.display.is_some())
        .min_by_key(|e| e.timestamp.unwrap_or(i64::MAX))
        .and_then(|e| e.display.clone())
        .map(|d| truncate(&strip_command_tags(&d), 80))
}

/// cwd for a uuid, from history (literal path).
fn cwd_for(uuid: &str, hist: &[HistEntry]) -> Option<String> {
    hist.iter()
        .filter(|e| e.session_id.as_deref() == Some(uuid))
        .find_map(|e| e.project.clone())
}

/// session timestamp = max history timestamp for that uuid.
fn ts_for(uuid: &str, hist: &[HistEntry]) -> Option<i64> {
    hist.iter()
        .filter(|e| e.session_id.as_deref() == Some(uuid))
        .filter_map(|e| e.timestamp)
        .max()
}

/// Is any live process holding this uuid's transcript open? (running vs quit)
fn is_running(uuid: &str) -> bool {
    let path = match transcript_for(uuid) {
        Some(p) => p,
        None => return false,
    };
    Command::new("lsof")
        .arg("--")
        .arg(&path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Candidate sessions for $PWD, newest first: Vec<(ts, sessionId)>.
fn candidates_for_pwd(hist: &[HistEntry], pwd: &str) -> Vec<(i64, String)> {
    // keep max ts per sessionId among rows whose project == pwd
    let mut best: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for e in hist {
        if e.project.as_deref() == Some(pwd) {
            if let Some(sid) = &e.session_id {
                let ts = e.timestamp.unwrap_or(0);
                let slot = best.entry(sid.clone()).or_insert(ts);
                if ts > *slot {
                    *slot = ts;
                }
            }
        }
    }
    let mut v: Vec<(i64, String)> = best.into_iter().map(|(sid, ts)| (ts, sid)).collect();
    v.sort_by_key(|(ts, _)| std::cmp::Reverse(*ts));
    v
}

/// Globally newest transcript by mtime (fallback when history has nothing).
/// Non-uuid `.jsonl` stems are skipped so a stray file never masquerades as a session.
fn newest_transcript_uuid() -> Option<String> {
    let mut newest: Option<(SystemTime, String)> = None;
    for proj in fs::read_dir(proot()).ok()?.flatten() {
        let pj = proj.path();
        if !pj.is_dir() {
            continue;
        }
        for f in fs::read_dir(&pj).ok().into_iter().flatten().flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if !is_uuid(stem) {
                continue;
            }
            let mtime = f.metadata().and_then(|m| m.modified()).ok();
            if let Some(mt) = mtime {
                if newest.as_ref().map(|(t, _)| mt > *t).unwrap_or(true) {
                    newest = Some((mt, stem.to_string()));
                }
            }
        }
    }
    newest.map(|(_, s)| s)
}

// --------------------------------------------------------------------------- //
// Bookmark storage (locked, atomic)
// --------------------------------------------------------------------------- //
fn ensure_data_dir() {
    if let Err(e) = fs::create_dir_all(data_dir()) {
        die(&format!("cannot create data dir {}: {e}", data_dir().display()));
    }
}

fn load_bookmarks() -> Vec<Bookmark> {
    let f = match File::open(bookmarks_path()) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    BufReader::new(f)
        .lines()
        .map_while(Result::ok)
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Bookmark>(&l).ok())
        .collect()
}

/// Run `f` to transform the bookmark list, then persist atomically under an
/// exclusive lock (std `File::lock`, stable since Rust 1.89).
fn with_locked_bookmarks<F: FnOnce(&mut Vec<Bookmark>)>(f: F) {
    ensure_data_dir();
    let lock = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path())
        .unwrap_or_else(|e| die(&format!("cannot open lock file: {e}")));
    lock.lock()
        .unwrap_or_else(|e| die(&format!("cannot acquire lock: {e}")));

    let mut list = load_bookmarks();
    f(&mut list);

    // sort newest-first by inserted_at for a stable on-disk order
    list.sort_by_key(|b| std::cmp::Reverse(b.inserted_at));

    let tmp = data_dir().join(format!(".bm.{}.tmp", std::process::id()));
    {
        let mut out =
            File::create(&tmp).unwrap_or_else(|e| die(&format!("cannot write temp file: {e}")));
        for bm in &list {
            let line = serde_json::to_string(bm).unwrap();
            writeln!(out, "{line}").unwrap_or_else(|e| die(&format!("write failed: {e}")));
        }
    }
    fs::rename(&tmp, bookmarks_path())
        .unwrap_or_else(|e| die(&format!("atomic rename failed: {e}")));
    let _ = lock.unlock();
}

// --------------------------------------------------------------------------- //
// Clipboard (macOS pbcopy → Wayland wl-copy → X11 xclip/xsel; silent if none)
// --------------------------------------------------------------------------- //
fn copy_to_clipboard(text: &str) -> bool {
    let candidates: [(&str, &[&str]); 4] = [
        ("pbcopy", &[]),
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (cmd, args) in candidates {
        let child = Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        if let Ok(mut c) = child {
            if let Some(mut stdin) = c.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if c.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

// --------------------------------------------------------------------------- //
// Interactive prompt (reads from /dev/tty so it works even if stdin is piped)
// --------------------------------------------------------------------------- //
fn read_tty_line() -> Option<String> {
    if let Ok(mut tty) = File::open("/dev/tty") {
        let mut buf = Vec::new();
        // read one line byte-by-byte
        let mut byte = [0u8; 1];
        loop {
            match tty.read(&mut byte) {
                Ok(0) => break,
                Ok(_) => {
                    if byte[0] == b'\n' {
                        break;
                    }
                    buf.push(byte[0]);
                }
                Err(_) => break,
            }
        }
        return Some(String::from_utf8_lossy(&buf).trim().to_string());
    }
    None
}

enum Confirm {
    Accept,
    Pick,
    Abort,
    Edit(String),
}

/// Show the confirmation block. `proposed` overrides the displayed name (e.g. a
/// user-supplied `slug=`); otherwise it falls back to Claude's slug / first prompt.
fn confirm_one(uuid: &str, hist: &[HistEntry], proposed: Option<&str>) -> Confirm {
    let cwd = cwd_for(uuid, hist).unwrap_or_else(cur_dir);
    let ts = ts_for(uuid, hist).unwrap_or(0);
    let auto = auto_name(uuid, hist);
    let shown = proposed.unwrap_or(&auto);
    let running = if is_running(uuid) { "   [running]" } else { "" };
    eprintln!("Bookmark this session?");
    eprintln!("  name: {shown}");
    eprintln!("  uuid: {uuid}");
    eprintln!("  cwd:  {cwd}");
    eprintln!("  when: {}{}", fmt_ts(ts), running);
    eprint!("[Enter=yes · e=edit name · n=abort · p=pick another session] ");
    let _ = std::io::stderr().flush();
    match read_tty_line().as_deref() {
        Some("") | Some("y") | Some("Y") | Some("yes") | None => Confirm::Accept,
        Some("e") | Some("E") => {
            eprint!("new name (slug): ");
            let _ = std::io::stderr().flush();
            match read_tty_line() {
                Some(n) if !n.trim().is_empty() => Confirm::Edit(n.trim().to_string()),
                _ => Confirm::Accept, // empty edit -> keep proposed
            }
        }
        Some("p") | Some("P") => Confirm::Pick,
        _ => {
            eprintln!("aborted.");
            Confirm::Abort
        }
    }
}

fn pick_from(cands: &[(i64, String)], hist: &[HistEntry]) -> Option<String> {
    eprintln!("Recent sessions in {}:", cur_dir());
    for (i, (ts, sid)) in cands.iter().enumerate() {
        let label = auto_name(sid, hist);
        let tag = if is_running(sid) { " [running]" } else { "" };
        eprintln!(
            "  {:>2}) {:<50} [{}]{}  {}",
            i + 1,
            truncate(&label, 50),
            fmt_ts(*ts),
            tag,
            &sid[..8.min(sid.len())]
        );
    }
    eprint!("pick # (or blank to abort): ");
    let _ = std::io::stderr().flush();
    let choice = read_tty_line().unwrap_or_default();
    if choice.is_empty() {
        eprintln!("aborted.");
        return None;
    }
    match choice.parse::<usize>() {
        Ok(n) if n >= 1 && n <= cands.len() => Some(cands[n - 1].1.clone()),
        _ => {
            eprintln!("invalid choice.");
            None
        }
    }
}

fn cur_dir() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".into())
}

// --------------------------------------------------------------------------- //
// Name resolution (pure — the stored-name precedence, levels 3–7)
// --------------------------------------------------------------------------- //
/// Compute the auto-derived bookmark name from the enrichment fields, in order:
/// latest `aiTitle` > `--fallback` > frozen slug > first prompt > `session-<uuid8>`.
/// (Levels 1–2 — an inline edit or an explicit positional name — are applied by
/// the caller, which overrides this result.)
fn resolve_name(
    ai: Option<&str>,
    fallback: Option<&str>,
    slug: &str,
    first: &str,
    uuid: &str,
) -> String {
    ai.map(slugify)
        .filter(|s| !s.is_empty())
        .or_else(|| fallback.map(slugify).filter(|s| !s.is_empty()))
        .or_else(|| (!slug.is_empty()).then(|| slug.to_string()))
        .or_else(|| {
            let s = slugify(first);
            (!s.is_empty()).then_some(s)
        })
        .unwrap_or_else(|| format!("session-{}", &uuid[..8.min(uuid.len())]))
}

// --------------------------------------------------------------------------- //
// Commands
// --------------------------------------------------------------------------- //
fn cmd_insert(
    pos1: Option<String>,
    pos2: Option<String>,
    yes: bool,
    pick: bool,
    fallback: Option<String>,
    recap: Option<String>,
) {
    let hist = read_history();

    // classify the two positionals in any order:
    //   `slug=X` / `name=X` -> explicit name;  a uuid -> uuid;  else -> name.
    let mut name_arg: Option<String> = None;
    let mut uuid_arg: Option<String> = None;
    for tok in [pos1, pos2].into_iter().flatten() {
        if tok.is_empty() {
            continue;
        }
        if let Some(v) = tok
            .strip_prefix("slug=")
            .or_else(|| tok.strip_prefix("name="))
        {
            if !v.is_empty() {
                name_arg = Some(v.to_string());
            }
        } else if is_uuid(&tok) {
            uuid_arg = Some(tok);
        } else {
            name_arg = Some(tok);
        }
    }

    // resolve uuid (+ any name edited inline at the confirm prompt)
    let mut name_override: Option<String> = None;
    let resolved: String = if let Some(u) = uuid_arg {
        if !is_uuid(&u) {
            die(&format!("invalid uuid: {u}"));
        }
        u
    } else if let Some(env) = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|v| !v.is_empty())
    {
        env // slash-command path (inside Claude's shell)
    } else {
        let (u, ov) = resolve_interactive(&hist, yes, pick, name_arg.as_deref());
        name_override = ov;
        u
    };
    if !is_uuid(&resolved) {
        die(&format!("invalid uuid: {resolved}"));
    }

    // enrich (single transcript read for both fields)
    let (slug_opt, ai_opt) = transcript_meta(&resolved);
    let slug = slug_opt.unwrap_or_default();
    let first = first_prompt_for(&resolved, &hist).unwrap_or_default();
    let cwd = cwd_for(&resolved, &hist).unwrap_or_else(cur_dir);

    // name precedence: inline edit > slug=/positional arg > latest aiTitle
    //                  > --fallback (Claude-generated) > frozen slug > first prompt
    let auto = resolve_name(ai_opt.as_deref(), fallback.as_deref(), &slug, &first, &resolved);
    // stored names are spaceless: normalize whitespace to '-' (case preserved). The
    // auto-derived name is already slug-clean, so this only touches explicit/inline
    // names and the frozen slug; an empty result falls back to the auto name.
    let final_name = {
        let chosen = name_override.or(name_arg).unwrap_or_else(|| auto.clone());
        let n = normalize_name(&chosen);
        if n.is_empty() { auto } else { n }
    };

    let ts = ts_for(&resolved, &hist).unwrap_or_else(now_ms);
    let inserted_at = now_ms();
    let bm = Bookmark {
        name: final_name.clone(),
        uuid: resolved.clone(),
        cwd: cwd.clone(),
        slug,
        first_prompt: first,
        ts,
        inserted_at,
        recap,
    };
    let has_recap = bm.recap.is_some();

    // duplicate-uuid detection happens *inside* the lock, against the same
    // snapshot we write, so the warning can't disagree with the committed state.
    let mut prev_name: Option<String> = None;
    with_locked_bookmarks(|list| {
        if let Some(prev) = list.iter().find(|b| b.uuid == bm.uuid) {
            prev_name = Some(prev.name.clone());
        }
        list.retain(|b| b.uuid != bm.uuid); // dedup by uuid
        list.push(bm.clone());
    });
    if let Some(prev) = prev_name {
        if prev != final_name {
            eprintln!(
                "warning: session already bookmarked as '{prev}' — updating name to '{final_name}'"
            );
        } else {
            eprintln!(
                "warning: session already bookmarked as '{prev}' (existing record refreshed)"
            );
        }
    }

    println!("bookmarked  {final_name}  [{}]", fmt_ts(ts));
    println!("  uuid: {resolved}");
    println!("  cwd:  {cwd}");
    if has_recap {
        println!("  recap: saved");
    }
}

/// Returns (uuid, optional name override typed at the `e=edit` prompt).
fn resolve_interactive(
    hist: &[HistEntry],
    yes: bool,
    pick: bool,
    proposed: Option<&str>,
) -> (String, Option<String>) {
    let pwd = cur_dir();
    let cands = candidates_for_pwd(hist, &pwd);

    if cands.is_empty() {
        let nuid = newest_transcript_uuid()
            .unwrap_or_else(|| die(&format!("no sessions for {pwd} and no transcripts on disk")));
        if yes {
            return (nuid, None);
        }
        return match confirm_one(&nuid, hist, proposed) {
            Confirm::Accept => (nuid, None),
            Confirm::Pick => {
                // there is nothing else to choose from — treat `p` as accept.
                eprintln!("no other sessions to pick from — accepting this one.");
                (nuid, None)
            }
            Confirm::Edit(n) => (nuid, Some(n)),
            Confirm::Abort => std::process::exit(1),
        };
    }

    // rank: prefer newest not-running candidate
    let chosen = cands
        .iter()
        .find(|(_, sid)| !is_running(sid))
        .or_else(|| cands.first())
        .map(|(_, sid)| sid.clone())
        .unwrap();

    if yes {
        return (chosen, None);
    }

    if !pick {
        match confirm_one(&chosen, hist, proposed) {
            Confirm::Accept => return (chosen, None),
            Confirm::Edit(n) => return (chosen, Some(n)),
            Confirm::Pick => {} // fall through to picker
            Confirm::Abort => std::process::exit(1),
        }
    }

    match pick_from(&cands, hist) {
        Some(sid) => (sid, None),
        None => std::process::exit(1),
    }
}

fn sorted_bookmarks() -> Vec<Bookmark> {
    let mut bms = load_bookmarks();
    bms.sort_by_key(|b| std::cmp::Reverse(b.inserted_at));
    bms
}

fn print_bm_row(idx: usize, bm: &Bookmark) {
    println!(
        "#{:<3} {:<45} \"claude --resume {}\"  [{}]  {}",
        idx,
        bm.name,
        bm.uuid,
        fmt_ts(bm.ts),
        tilde(&bm.cwd)
    );
}

/// Pure page selector (tested): the absolute 1-based indices to print for a page.
/// `scope_dir` = None means all repos; Some(dir) keeps only bookmarks in that dir.
/// Indices are positions in the full sorted list, so `select N` stays valid.
fn page_indices(bms: &[Bookmark], scope_dir: Option<&str>, offset: usize, page: usize) -> Vec<usize> {
    bms.iter()
        .enumerate()
        .filter(|(_, bm)| scope_dir.is_none_or(|d| norm_path(&bm.cwd) == d))
        .map(|(i, _)| i + 1)
        .skip(offset)
        .take(page)
        .collect()
}

fn cmd_list(all: bool, arg: Option<String>) {
    let bms = sorted_bookmarks();
    if bms.is_empty() {
        println!("no bookmarks yet — run 'ccpin insert'");
        return;
    }

    // Scope defaults to the current dir; `-a` widens to all repos; an explicit
    // path arg targets that repo. A numeric arg is an offset into the scope.
    let mut scope_dir: Option<String> = if all { None } else { Some(expand_path(".")) };
    let mut offset = 0usize;
    if let Some(a) = arg.as_deref() {
        if is_path_arg(a) {
            scope_dir = Some(expand_path(a));
        } else {
            match a.parse::<usize>() {
                Ok(n) => offset = n,
                Err(_) => {
                    usage_err("list: expected an offset (number) or a path (. or ~/<path>)")
                }
            }
        }
    }

    let page = page_indices(&bms, scope_dir.as_deref(), offset, 10);
    for idx in &page {
        print_bm_row(*idx, &bms[*idx - 1]);
    }

    if page.is_empty() {
        let total = match scope_dir.as_deref() {
            None => bms.len(),
            Some(d) => bms.iter().filter(|b| norm_path(&b.cwd) == d).count(),
        };
        match (scope_dir.as_deref(), total) {
            (Some(d), 0) => println!("no bookmarks for {}", tilde(d)),
            (Some(d), n) => println!("(no more — {n} bookmark(s) in {})", tilde(d)),
            (None, n) => println!("(no more — {n} bookmark(s) total)"),
        }
    }
}

fn find_bookmark(key: &str) -> Option<Bookmark> {
    let bms = sorted_bookmarks();
    if let Ok(n) = key.parse::<usize>() {
        if n >= 1 {
            return bms.get(n - 1).cloned();
        }
    }
    bms.into_iter().find(|b| b.name == key)
}

fn cmd_select(key: &str, run: bool) {
    let bm = find_bookmark(key).unwrap_or_else(|| die(&format!("no bookmark matching '{key}'")));
    if !Path::new(&bm.cwd).is_dir() {
        eprintln!("warning: cwd no longer exists: {}", bm.cwd);
    }
    if transcript_for(&bm.uuid).is_none() {
        eprintln!(
            "warning: transcript gone (session may be unresumable): {}",
            bm.uuid
        );
    }
    // recap (if any) goes to stderr so stdout stays a pure, pipe-safe command.
    if let Some(recap) = &bm.recap {
        eprintln!("recap: {recap}");
    }
    // single-quote the cwd so metacharacters in the path can't break or inject
    // into the printed/copied command.
    let cmd = format!("cd -- {} && claude --resume {}", sh_quote(&bm.cwd), bm.uuid);
    if run {
        eprintln!("running: {cmd}");
        use std::os::unix::process::CommandExt;
        let err = Command::new("claude")
            .arg("--resume")
            .arg(&bm.uuid)
            .current_dir(&bm.cwd)
            .exec(); // replaces this process on success
        die(&format!("failed to exec claude: {err}"));
    }
    println!("{cmd}");
    if copy_to_clipboard(&cmd) {
        eprintln!("(copied to clipboard)");
    }
}

fn cmd_history(all: bool, num: Option<usize>, arg: Option<String>) {
    let hist = read_history();
    if hist.is_empty() {
        die("no history.jsonl found (or it is empty)");
    }

    // Scope defaults to the current dir; `-a` widens to all repos; an explicit
    // path arg targets that repo. A numeric arg is a positional count.
    let mut path_filter: Option<String> = if all { None } else { Some(expand_path(".")) };
    let mut pos_count: Option<usize> = None;
    if let Some(a) = arg {
        if is_path_arg(&a) {
            path_filter = Some(expand_path(&a));
        } else if let Ok(c) = a.parse::<usize>() {
            pos_count = Some(c);
        } else {
            usage_err("history: expected a count (number) or a path (. or ~/<path>)");
        }
    }
    // group by sessionId: recency = max ts, label = earliest display
    use std::collections::HashMap;
    let mut recent: HashMap<String, i64> = HashMap::new();
    let mut label_ts: HashMap<String, (i64, String)> = HashMap::new();
    let mut proj: HashMap<String, String> = HashMap::new();
    for e in &hist {
        let sid = match &e.session_id {
            Some(s) => s.clone(),
            None => continue,
        };
        let ts = e.timestamp.unwrap_or(0);
        let r = recent.entry(sid.clone()).or_insert(ts);
        if ts > *r {
            *r = ts;
        }
        if let Some(d) = &e.display {
            let slot = label_ts.entry(sid.clone()).or_insert((i64::MAX, String::new()));
            if ts < slot.0 {
                *slot = (ts, d.clone());
            }
        }
        if let Some(p) = &e.project {
            proj.entry(sid.clone()).or_insert_with(|| p.clone());
        }
    }
    let mut rows: Vec<(i64, String, String, String)> = recent
        .into_iter()
        .map(|(sid, ts)| {
            let label = label_ts
                .get(&sid)
                .map(|(_, d)| d.clone())
                .unwrap_or_default();
            let path = proj.get(&sid).cloned().unwrap_or_default();
            (ts, sid, label, path)
        })
        .collect();
    rows.sort_by_key(|(ts, ..)| std::cmp::Reverse(*ts));

    // path filter: keep only sessions in that repo (show all matching by default)
    if let Some(pf) = &path_filter {
        rows.retain(|(_, _, _, p)| norm_path(p) == *pf);
    }

    // limit: --num / positional count win; else 20 in every scope
    let limit = num.or(pos_count).unwrap_or(20);

    let mut shown = 0;
    for (i, (ts, sid, label, path)) in rows.into_iter().take(limit).enumerate() {
        let label = truncate(&strip_command_tags(&label), 45);
        println!(
            "#{:<3} {:<45} \"claude --resume {}\"  [{}]  {}",
            i + 1,
            label,
            sid,
            fmt_ts(ts),
            tilde(&path)
        );
        shown += 1;
    }
    if shown == 0 {
        if let Some(pf) = &path_filter {
            println!("no sessions for {}", tilde(pf));
        }
    }
}

/// Expand one token to a set of 1-based indices, if it is a range.
/// Bracket forms: `[>A<B]` (A<i<B), `[>A]` (i>A), `[<B]` (i<B). Dash: `A-B` inclusive.
fn parse_range(tok: &str, total: usize) -> Option<Vec<usize>> {
    if tok.starts_with('[') && tok.ends_with(']') {
        let c = BRACKET_RE.captures(tok)?;
        if c.get(1).is_none() && c.get(2).is_none() {
            return None;
        }
        let start = c
            .get(1)
            .map(|m| m.as_str().parse::<usize>().unwrap() + 1)
            .unwrap_or(1)
            .max(1);
        let end = c
            .get(2)
            .map(|m| m.as_str().parse::<usize>().unwrap().saturating_sub(1))
            .unwrap_or(total)
            .min(total);
        return Some(if start > end {
            vec![]
        } else {
            (start..=end).collect()
        });
    }
    if let Some(c) = DASH_RE.captures(tok) {
        let a: usize = c[1].parse().unwrap();
        let b: usize = c[2].parse().unwrap();
        let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
        let (lo, hi) = (lo.max(1), hi.min(total));
        return Some(if lo > hi { vec![] } else { (lo..=hi).collect() });
    }
    None
}

fn cmd_delete(keys: Vec<String>, all: bool, yes: bool) {
    let bms = sorted_bookmarks();
    if bms.is_empty() {
        die("no bookmarks to delete");
    }

    if all {
        if !yes {
            eprint!("delete ALL {} bookmark(s)? [y/N] ", bms.len());
            let _ = std::io::stderr().flush();
            match read_tty_line().as_deref() {
                Some("y") | Some("Y") | Some("yes") => {}
                _ => {
                    eprintln!("aborted.");
                    std::process::exit(1);
                }
            }
        }
        let n = bms.len();
        with_locked_bookmarks(|list| list.clear());
        println!("deleted all {n} bookmark(s)");
        return;
    }

    if keys.is_empty() {
        usage_err("delete: need indices/names, a range, or --all");
    }

    // accept comma- or space-separated tokens
    let spec = keys.join(",");
    let mut targets: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut unmatched: Vec<String> = Vec::new();
    for tok in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(idxs) = parse_range(tok, bms.len()) {
            for i in idxs {
                if let Some(b) = bms.get(i - 1) {
                    targets.insert(b.uuid.clone());
                }
            }
        } else if let Ok(n) = tok.parse::<usize>() {
            match bms.get(n.wrapping_sub(1)) {
                Some(b) if n >= 1 => {
                    targets.insert(b.uuid.clone());
                }
                _ => unmatched.push(tok.to_string()),
            }
        } else if let Some(b) = bms.iter().find(|b| b.name == tok) {
            targets.insert(b.uuid.clone());
        } else {
            unmatched.push(tok.to_string());
        }
    }

    if targets.is_empty() {
        die(&format!("nothing matched: {spec}"));
    }
    let n = targets.len();
    with_locked_bookmarks(|list| list.retain(|b| !targets.contains(&b.uuid)));
    println!("deleted {n} bookmark(s)");
    if !unmatched.is_empty() {
        eprintln!("warning: no match for: {}", unmatched.join(", "));
    }
}

fn cmd_rename(key: &str, new: &str) {
    let bm = find_bookmark(key).unwrap_or_else(|| die(&format!("no bookmark matching '{key}'")));
    let uuid = bm.uuid.clone();
    let new = new.to_string();
    with_locked_bookmarks(|list| {
        for b in list.iter_mut() {
            if b.uuid == uuid {
                b.name = new.clone();
            }
        }
    });
    println!("renamed {key} -> {new}");
}

// --------------------------------------------------------------------------- //
// main
// --------------------------------------------------------------------------- //
const KNOWN_SUBCOMMANDS: &[&str] = &[
    "insert", "add", "pin", "list", "ls", "select", "sel", "use", "history", "hist", "delete",
    "rm", "del", "rename", "mv", "help",
];

/// Pure argv rewriter (tested): applies default dispatch and the `--<digits>`
/// shorthand. `raw` is the full argv including argv[0].
fn preprocess_argv(raw: Vec<String>) -> Vec<String> {
    let prog = raw.first().cloned().unwrap_or_else(|| "ccpin".into());
    let rest: Vec<String> = raw.into_iter().skip(1).collect();
    let mut out: Vec<String> = vec![prog];

    // Default dispatch:
    //   no args                              -> `list`
    //   first arg not a subcommand/flag      -> `select <arg...>`  (e.g. `cs 1`, `cs my-name`)
    if rest.is_empty() {
        out.push("list".into());
        return out;
    }
    let first = rest[0].as_str();
    if first == "-a" || first == "--all" {
        // a leading scope flag (`cs -a`) lists all repos, mirroring bare `cs` -> list
        out.push("list".into());
    } else if !first.starts_with('-') && !KNOWN_SUBCOMMANDS.contains(&first) {
        // a bare path (`cs .`, `cs ~/x`) lists that repo; anything else selects
        out.push(if is_path_arg(first) { "list" } else { "select" }.into());
    }

    // Translate a leading `--<digits>` token (e.g. `history --100`) into `--num <digits>`.
    for a in rest {
        if let Some(c) = DIGIT_FLAG_RE.captures(&a) {
            out.push("--num".into());
            out.push(c[1].to_string());
        } else {
            out.push(a);
        }
    }
    out
}

fn preprocess_args() -> Vec<String> {
    preprocess_argv(std::env::args().collect())
}

fn main() {
    // Restore default SIGPIPE so piping to `head`/`grep` exits cleanly instead of
    // panicking with "Broken pipe" (Rust ignores SIGPIPE by default).
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse_from(preprocess_args());
    match cli.cmd {
        Cmd::Insert {
            name,
            uuid,
            yes,
            pick,
            fallback,
            recap,
        } => cmd_insert(name, uuid, yes, pick, fallback, recap),
        Cmd::List { all, arg } => cmd_list(all, arg),
        Cmd::Select { key, run } => {
            if key.is_empty() {
                usage_err("select: need an index or name");
            }
            cmd_select(&key, run);
        }
        Cmd::History { all, num, arg } => cmd_history(all, num, arg),
        Cmd::Delete { keys, all, yes } => cmd_delete(keys, all, yes),
        Cmd::Rename { key, new } => cmd_rename(&key, &new),
    }
}

// --------------------------------------------------------------------------- //
// Tests
// --------------------------------------------------------------------------- //
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basics() {
        assert_eq!(slugify("Hello World"), "hello-world");
        assert_eq!(slugify("BP-9631"), "bp-9631"); // hyphens preserved
        assert_eq!(slugify("  spaced   out  "), "spaced-out"); // trim + collapse
        assert_eq!(slugify("a__b  c!!d"), "a-b-c-d"); // runs of punctuation/space collapse to one dash
        assert_eq!(slugify("a--b"), "a--b"); // literal hyphens are preserved verbatim (e.g. BP-9631)
        assert_eq!(slugify("!!!"), ""); // all punctuation -> empty
        // 80-char cap
        let long = "a".repeat(200);
        assert_eq!(slugify(&long).chars().count(), 80);
    }

    #[test]
    fn normalize_name_spaces() {
        // spaces become dashes; case and other characters are preserved
        assert_eq!(normalize_name("My API Spike"), "My-API-Spike");
        // runs of whitespace collapse to a single dash
        assert_eq!(normalize_name("fix   kafka"), "fix-kafka");
        // tabs/newlines are whitespace too
        assert_eq!(normalize_name("a\tb\nc"), "a-b-c");
        // leading/trailing whitespace and dashes are trimmed
        assert_eq!(normalize_name("  BP-9631 patch  "), "BP-9631-patch");
        assert_eq!(normalize_name("-edge-"), "edge");
        // literal hyphens (no whitespace) are left untouched
        assert_eq!(normalize_name("already-a-slug"), "already-a-slug");
        // all-whitespace collapses to empty (caller falls back to the auto name)
        assert_eq!(normalize_name("   "), "");
        assert_eq!(normalize_name(""), "");
    }

    #[test]
    fn is_uuid_cases() {
        assert!(is_uuid("af3247ea-08fd-4de1-81dd-709bb8975f49"));
        assert!(!is_uuid("af3247ea-08fd-4de1-81dd-709bb8975f4")); // too short
        assert!(!is_uuid("af3247ea-08fd-4de1-81dd-709bb8975f499")); // too long
        assert!(!is_uuid("af3247ea008fd-4de1-81dd-709bb8975f49")); // dash in wrong spot
        assert!(!is_uuid("gf3247ea-08fd-4de1-81dd-709bb8975f49")); // non-hex 'g'
        assert!(!is_uuid("")); // empty
    }

    #[test]
    fn parse_range_forms() {
        // dash range inclusive
        assert_eq!(parse_range("6-7", 100), Some(vec![6, 7]));
        // reversed dash range normalizes
        assert_eq!(parse_range("7-6", 100), Some(vec![6, 7]));
        // [>A<B] is strictly between
        assert_eq!(parse_range("[>5<8]", 100), Some(vec![6, 7]));
        // [>A] is i > A, clamped to total
        assert_eq!(parse_range("[>21]", 23), Some(vec![22, 23]));
        // [<B] is i < B
        assert_eq!(parse_range("[<8]", 100), Some(vec![1, 2, 3, 4, 5, 6, 7]));
        // empty brackets -> not a range
        assert_eq!(parse_range("[]", 100), None);
        // clamping to total
        assert_eq!(parse_range("5-9", 6), Some(vec![5, 6]));
        // start > end after clamp -> empty vec (still a valid range match)
        assert_eq!(parse_range("[>10<3]", 100), Some(vec![]));
        // not a range at all
        assert_eq!(parse_range("abc", 100), None);
        assert_eq!(parse_range("3", 100), None);
    }

    #[test]
    fn norm_path_trailing_slash() {
        assert_eq!(norm_path("/a/b/"), "/a/b");
        assert_eq!(norm_path("/a/b"), "/a/b");
        assert_eq!(norm_path("/"), "/");
        assert_eq!(norm_path(""), "/");
    }

    #[test]
    fn expand_and_tilde_home() {
        let h = home();
        let hs = h.to_string_lossy().to_string();
        // `~` expands to home; `~/x` joins
        assert_eq!(expand_path("~"), norm_path(&hs));
        assert_eq!(expand_path("~/x"), norm_path(&format!("{hs}/x")));
        // `.` expands to cwd
        assert_eq!(expand_path("."), norm_path(&cur_dir()));
        // absolute path with trailing slash normalizes
        assert_eq!(expand_path("/tmp/foo/"), "/tmp/foo");
        // tilde abbreviates the home prefix
        assert_eq!(tilde(&hs), "~");
        assert_eq!(tilde(&format!("{hs}/x")), "~/x");
        assert_eq!(tilde("/elsewhere"), "/elsewhere");
        assert_eq!(tilde(""), "?");
    }

    #[test]
    fn strip_command_tags_removes_markers() {
        assert_eq!(
            strip_command_tags("<command-name>foo</command-name>"),
            "foo"
        );
        assert_eq!(
            strip_command_tags("<command-message>hi</command-message> there"),
            "hi there"
        );
        assert_eq!(strip_command_tags("plain text"), "plain text");
    }

    #[test]
    fn truncate_char_boundary() {
        // multibyte input must not split a codepoint
        assert_eq!(truncate("héllo", 3), "hél");
        assert_eq!(truncate("日本語テスト", 3), "日本語");
        assert_eq!(truncate("short", 100), "short");
    }

    #[test]
    fn sh_quote_escapes() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote("with space"), "'with space'");
        assert_eq!(sh_quote("a$b`c\"d"), "'a$b`c\"d'"); // metachars neutralized inside ''
        assert_eq!(sh_quote("it's"), "'it'\\''s'"); // embedded single quote
        assert_eq!(sh_quote(""), "''");
        // round-trip sanity: the classic injection payload stays contained
        assert_eq!(
            sh_quote("/a'; rm -rf /"),
            "'/a'\\''; rm -rf /'"
        );
    }

    #[test]
    fn preprocess_argv_dispatch() {
        let p = |args: &[&str]| {
            let raw: Vec<String> = std::iter::once("ccpin")
                .chain(args.iter().copied())
                .map(String::from)
                .collect();
            preprocess_argv(raw)
        };
        // no args -> list
        assert_eq!(p(&[]), vec!["ccpin", "list"]);
        // bare index -> select 1
        assert_eq!(p(&["1"]), vec!["ccpin", "select", "1"]);
        // bare name -> select <name>
        assert_eq!(p(&["my-name"]), vec!["ccpin", "select", "my-name"]);
        // bare path -> list .
        assert_eq!(p(&["."]), vec!["ccpin", "list", "."]);
        assert_eq!(p(&["~/x"]), vec!["ccpin", "list", "~/x"]);
        // known verb untouched
        assert_eq!(p(&["history"]), vec!["ccpin", "history"]);
        assert_eq!(p(&["ls"]), vec!["ccpin", "ls"]);
        // --N shorthand rewrites to --num N
        assert_eq!(
            p(&["history", "--100"]),
            vec!["ccpin", "history", "--num", "100"]
        );
        // leading scope flag -> list (mirrors bare `ccpin` -> list)
        assert_eq!(p(&["-a"]), vec!["ccpin", "list", "-a"]);
        assert_eq!(p(&["--all"]), vec!["ccpin", "list", "--all"]);
        // scope flag after an explicit subcommand is passed through untouched
        assert_eq!(p(&["ls", "-a"]), vec!["ccpin", "ls", "-a"]);
        assert_eq!(p(&["history", "-a"]), vec!["ccpin", "history", "-a"]);
        // other leading flags: no default dispatch injected
        assert_eq!(p(&["--nope"]), vec!["ccpin", "--nope"]);
    }

    #[test]
    fn page_indices_scope_and_offset() {
        fn bm(cwd: &str) -> Bookmark {
            Bookmark {
                name: cwd.into(),
                uuid: "u".into(),
                cwd: cwd.into(),
                slug: String::new(),
                first_prompt: String::new(),
                ts: 0,
                inserted_at: 0,
                recap: None,
            }
        }
        let bms = vec![bm("/a"), bm("/b"), bm("/a"), bm("/c"), bm("/a")];
        // all repos (None): absolute indices, paginated
        assert_eq!(page_indices(&bms, None, 0, 10), vec![1, 2, 3, 4, 5]);
        assert_eq!(page_indices(&bms, None, 2, 2), vec![3, 4]);
        assert_eq!(page_indices(&bms, None, 0, 2), vec![1, 2]);
        // scope filter keeps only matches, but with their ABSOLUTE indices
        assert_eq!(page_indices(&bms, Some("/a"), 0, 10), vec![1, 3, 5]);
        // offset applies within the filtered scope
        assert_eq!(page_indices(&bms, Some("/a"), 1, 10), vec![3, 5]);
        // no matches -> empty
        assert_eq!(page_indices(&bms, Some("/zzz"), 0, 10), Vec::<usize>::new());
    }

    #[test]
    fn resolve_name_precedence() {
        let u = "af3247ea-08fd-4de1-81dd-709bb8975f49";
        // level 3: aiTitle wins, slugified
        assert_eq!(
            resolve_name(Some("My Cool Title"), Some("fb"), "the-slug", "first prompt", u),
            "my-cool-title"
        );
        // level 4: no aiTitle -> fallback (slugified)
        assert_eq!(
            resolve_name(None, Some("Fall Back"), "the-slug", "first prompt", u),
            "fall-back"
        );
        // aiTitle that slugifies to empty falls through to fallback
        assert_eq!(
            resolve_name(Some("!!!"), Some("fb-name"), "the-slug", "first", u),
            "fb-name"
        );
        // level 5: no aiTitle/fallback -> frozen slug (used verbatim)
        assert_eq!(
            resolve_name(None, None, "frozen-slug", "first prompt", u),
            "frozen-slug"
        );
        // level 6: only the first prompt -> slugified
        assert_eq!(
            resolve_name(None, None, "", "First Prompt Here", u),
            "first-prompt-here"
        );
        // level 7: nothing -> session-<uuid8>
        assert_eq!(resolve_name(None, None, "", "", u), "session-af3247ea");
    }

    #[test]
    fn storage_round_trip() {
        // isolate to a private data dir; no other test reads XDG_DATA_HOME.
        let dir = std::env::temp_dir().join(format!("ccpin-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("XDG_DATA_HOME", &dir);

        assert!(load_bookmarks().is_empty());

        let mk = |uuid: &str, name: &str, inserted: i64, recap: Option<&str>| Bookmark {
            name: name.into(),
            uuid: uuid.into(),
            cwd: "/tmp".into(),
            slug: String::new(),
            first_prompt: String::new(),
            ts: 0,
            inserted_at: inserted,
            recap: recap.map(String::from),
        };
        let u1 = "11111111-1111-4111-8111-111111111111";
        let u2 = "22222222-2222-4222-8222-222222222222";

        with_locked_bookmarks(|l| l.push(mk(u1, "first", 100, Some("a recap for u1"))));
        with_locked_bookmarks(|l| l.push(mk(u2, "second", 200, None)));
        // re-insert u1 with a new name: dedup by uuid + refresh
        with_locked_bookmarks(|l| {
            l.retain(|b| b.uuid != u1);
            l.push(mk(u1, "first-renamed", 300, Some("a recap for u1")));
        });

        let loaded = sorted_bookmarks();
        assert_eq!(loaded.len(), 2); // deduped, not tripled
        // sorted newest-first by inserted_at: u1(300) then u2(200)
        assert_eq!(loaded[0].uuid, u1);
        assert_eq!(loaded[0].name, "first-renamed");
        assert_eq!(loaded[0].recap.as_deref(), Some("a recap for u1")); // recap round-trips
        assert_eq!(loaded[1].uuid, u2);
        assert_eq!(loaded[1].recap, None); // recap-less row loads as None

        // "latest insert wins": re-insert u1 with no recap -> the old recap is dropped
        with_locked_bookmarks(|l| {
            l.retain(|b| b.uuid != u1);
            l.push(mk(u1, "first-renamed", 300, None));
        });
        let reloaded = sorted_bookmarks();
        assert_eq!(reloaded[0].uuid, u1);
        assert_eq!(reloaded[0].recap, None);

        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var("XDG_DATA_HOME");
    }
}
