use crate::theme::ThemeName;
use clap::{Parser, Subcommand};
use clap_complete::Shell;
use std::path::PathBuf;

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("JQPLAY_GIT_SHA"), ")");

const AFTER_HELP: &str = "\
Prerequisites:
  jq   required. Used for all JSON validation/formatting and filter execution.

Layout:
  +----------------------------------------------------------+
  |                    jq Filter (top, short)                |
  +------------------------------+---------------------------+
  |     JSON Input (left)        |      Result (right)       |
  +------------------------------+---------------------------+
  Each pane scrolls independently (arrows, PageUp/PageDown or b/Space, Home/End,
  mouse wheel, dragging the scrollbar). Clicking a pane focuses it; clicking in the filter text also puts the cursor there. In JSON Input and Result, / starts an incremental search of that pane (smart-case; Enter
  keeps it, n / N jump to the next / previous match, Esc ends it). They are view-only (except that double-clicking a value in
  JSON Input adds `select(<full key path> == <value>)` at the front of the filter, or as an extra `and` in a
  select that is already first (double-clicking the same value again removes it); inside arrays `any(.items[]; ...)` is used; for an array input or slurp the
  elements are the records and the filter starts with `.[] | select(...)`). Double-clicking a key instead adds
  `{key: <full key path>}` as the last stage of the filter (or as one more entry of an object that is already
  last), so the output holds that key's value of each record; inside arrays the values are collected into an
  array (`[.items[].id]`); a key that is already taken is named after its parents (`o.id`); double-clicking it
  again removes it. Load JSON via a file argument,
  stdin, or Ctrl+F. On accepting (q in the JSON/Result panes, Ctrl+Q anywhere) the current filter is printed to
  stdout as: jq [-r] [-c] [-S] [-s] '<filter>', with the flags that are on (colour is left out)
  Empty input (empty or whitespace-only stdin or file) exits at once, silently, with status 0.
  When stdout is not a terminal (a pipe or file), jqplay opens no UI and copies its input to stdout unchanged.

Global keybindings:
  Tab / Shift+Tab   switch focus between panes (next / previous)
  q / Ctrl+Q        accept and exit: code 0, prints the current jq filter
                    (q in the JSON/Result panes, Ctrl+Q anywhere)
  Ctrl+C            abort: code 1, prints nothing
  Ctrl+S            save the text of the focused pane to a path: the JSON pane
                    saves the input (default input.json), the Result and filter
                    panes save the output (default output.json); Ctrl+Y also
                    does this from the JSON or Result pane
  Esc               dismiss a status message / close the completion popup
  Ctrl+F            reload the JSON from its source file (not for stdin)
  Enter / Alt+Enter / Ctrl+J  insert a newline in the filter (Enter with the popup open accepts the suggestion; Shift+Enter in terminals\n                    with the kitty keyboard protocol); the pane grows with its lines\n  Up / Down         (filter pane, popup closed) move between lines, then recall\n                    previous/next filter from the first/last line

Single keys (JSON Input or Result pane only, so they never clash with typing):
  r                 raw output (-r)            c   compact output (-c)
  S                 sort keys (-S)             s   slurp (-s)
  C                 syntax coloring

jq-key completion (filter pane only):
  The popup opens by itself while you type a path token (starting with '.').
  Ctrl+Space      open it manually
  Tab / Shift+Tab step through the matches while it is open (else switch focus)
  Up / Down       move the selection; Enter accepts it, Esc closes
  Typing narrows the list; a boundary character (space, |, (, ...) closes it.

Readline editing (filter pane only; overrides Ctrl+Y save there; use Ctrl+S):
  Ctrl+A / Ctrl+E   start / end of line      Ctrl+K   kill to end of line
  Ctrl+D            delete char under cursor Ctrl+U   kill to start of line
  Ctrl+W            kill previous word       Ctrl+Y   yank last kill
  Ctrl+T            transpose two characters

Selection (filter pane only):
  Double-click      select the word under the pointer, triple-click the line (and copy it);
                    dragging after either extends the selection by whole words / lines
  Drag the mouse    select text; on release it is copied to the system clipboard (OSC 52,
                    so it also works over SSH; in tmux set `set-clipboard on`)
  Ctrl+X            cut the selection (to the clipboard; Ctrl+Y brings it back)
  Alt+W / Ctrl+Ins  copy the selection (Ctrl+C aborts, so it cannot copy)
  Typing, Backspace or Delete replaces/removes the selection; Esc or any cursor key drops it.
  Paste into the filter with your terminal's paste shortcut (Ctrl+Shift+V, Cmd+V, middle-click).

Config file (TOML, optional): ~/.config/jqplay/config.toml with keys theme,
raw, compact, sort_keys, slurp, color, history_file, mouse, autocomplete, autopair (auto-close\nbrackets and quotes in the filter line, default true) and timeout_secs (stop a jq run after this many\nseconds, default 60, 0 = never). Flags override it.

Examples:
  jqplay data.json
  cat data.json | jqplay
  jqplay data.json --filter '.items[] | select(.active)'";

#[derive(Debug, Parser)]
#[command(name = "jqplay", args_conflicts_with_subcommands = true, version = VERSION, about = "A terminal UI for exploring JSON with jq, inspired by jqplay.org.", after_help = AFTER_HELP)]
pub struct Cli {
    /// JSON file to preload (omit to read from stdin, if piped)
    pub file: Option<PathBuf>,
    /// Initial jq filter
    #[arg(long)]
    pub filter: Option<String>,
    /// Color theme, set at startup only [default: solarized-dark]
    #[arg(long, value_enum)]
    pub theme: Option<ThemeName>,
    /// Start with raw output (-r) enabled
    #[arg(long)]
    pub raw: bool,
    /// Start with compact output (-c) enabled
    #[arg(long)]
    pub compact: bool,
    /// Start with sort-keys output (-S) enabled
    #[arg(long)]
    pub sort_keys: bool,
    /// Start with slurp (-s) enabled, for NDJSON/concatenated JSON input
    #[arg(long)]
    pub slurp: bool,
    /// Force syntax coloring on at startup, even for a large file
    #[arg(long, conflicts_with = "no_color")]
    pub color: bool,
    /// Force syntax coloring off at startup (default: on, except inputs over 200KB)
    #[arg(long)]
    pub no_color: bool,
    /// Cross-session filter history file; an empty string disables it [default: ~/.local/state/jqplay/history]
    #[arg(long, value_name = "PATH")]
    pub history_file: Option<String>,
    /// Disable mouse handling
    #[arg(long)]
    pub no_mouse: bool,
    /// Read settings from this TOML file instead of the default location
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print a shell completion script and exit
    Completions {
        /// Shell to generate the script for
        shell: Shell,
    },
    /// Print the man page (roff) and exit
    Man,
}
