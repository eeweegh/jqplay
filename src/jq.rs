use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

// A jq run that takes longer than this is killed, so a filter that never ends cannot hold its slot forever.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

const MIB: usize = 1024 * 1024;

// jq's output is held in memory, so a filter that never stops printing (`repeat(.)`, `range(1e12)`) must not be
// allowed to fill it: such a run is killed once its output passes this many bytes, or, for a large input,
// eight times the input's size (printing it again, indented and coloured, needs that much room).
pub const OUTPUT_FLOOR: usize = 64 * MIB;

pub fn output_limit(input_len: usize) -> usize {
    OUTPUT_FLOOR.max(input_len.saturating_mul(8))
}

// Lists every path in the input as a jq-style accessor (`.a.b`, `.a[]`, `.a."odd key"`), for completion.
pub const JQPATHS_EXPR: &str = r#"
[
  path(..)  |
  map(
    select(type == "string" and (test("[^a-zA-Z0-9_]") or test("^[0-9]"))) |= "\"" + . + "\""
  ) |
  map(
    select(type == "number") |= "[]"
  ) | join(".")
] | sort | unique | .[] | split(".[") | join("[") | "." + .
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Options {
    pub raw: bool,
    pub compact: bool,
    pub sort_keys: bool,
    pub slurp: bool,
    pub color: bool,
}

// How a jq run ended; for everything but `Exited` the message is in `Output::stderr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Exited(i32),
    // Ended by a signal nobody here sent.
    Killed,
    SpawnFailed,
    TimedOut,
    // Printed more than the limit allows, so it was stopped (see `output_limit`).
    TooLarge,
    // Stopped because a newer request superseded it, or because the app is quitting.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub status: Status,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.status == Status::Exited(0)
    }

    pub fn cancelled(&self) -> bool {
        self.status == Status::Cancelled
    }

    fn failed(status: Status, message: String) -> Self {
        Self { status, stdout: String::new(), stderr: message }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Cancelled,
    TimedOut,
    TooLarge,
}

#[derive(Debug, Default)]
struct Running {
    child: Option<Child>,
    stop: Option<Stop>,
}

// Belongs to one jq run and lets whoever started it stop it: a request that supersedes it, quitting, or the
// timeout watchdog. Carries the run's time limit.
#[derive(Debug, Clone)]
pub struct Handle {
    running: Arc<Mutex<Running>>,
    timeout: Duration,
}

impl Default for Handle {
    fn default() -> Self {
        Self::new(DEFAULT_TIMEOUT)
    }
}

impl Handle {
    pub fn new(timeout: Duration) -> Self {
        Self { running: Arc::default(), timeout }
    }

    pub fn cancel(&self) {
        self.stop(Stop::Cancelled);
    }

    fn stop(&self, why: Stop) {
        let mut running = self.lock();
        running.stop.get_or_insert(why);
        if let Some(child) = running.child.as_mut() {
            let _ = child.kill();
        }
    }

    // A stop requested before the child existed still takes effect.
    fn attach(&self, mut child: Child) {
        let mut running = self.lock();
        if running.stop.is_some() {
            let _ = child.kill();
        }
        running.child = Some(child);
    }

    // Whether a stop was requested, for work that runs in-process and so cannot simply be killed.
    fn stopped(&self) -> bool {
        self.lock().stop.is_some()
    }

    fn lock(&self) -> MutexGuard<'_, Running> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub fn is_available() -> bool {
    Command::new("jq").arg("--version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok()
}

impl Options {
    // The flags that shape what jq prints or reads, without colour (that only matters on a screen).
    pub fn flags(self) -> Vec<&'static str> {
        [(self.raw, "-r"), (self.compact, "-c"), (self.sort_keys, "-S"), (self.slurp, "-s")]
            .into_iter()
            .filter_map(|(on, flag)| on.then_some(flag))
            .collect()
    }
}

// The jq command line that gives the output the options and the filter give here.
pub fn command_line(filter: &str, options: Options) -> String {
    let mut words = vec!["jq".to_string()];
    words.extend(options.flags().into_iter().map(String::from));
    words.push(shell_quote(&program(filter)));
    words.join(" ")
}

// jq reads an argument starting with '-' as an option; a leading space makes it the program (the
// portable way: jq 1.6 does not accept `--` before the program).
fn program(filter: &str) -> String {
    if filter.starts_with('-') { format!(" {filter}") } else { filter.to_string() }
}

// `text` as one word for a POSIX shell: in single quotes, which take everything literally except a single
// quote itself; that one closes the quotes, is escaped, and reopens them.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

pub fn build_argv(filter: &str, options: Options) -> Vec<String> {
    let mut argv = vec![if options.color { "-C" } else { "-M" }.to_string()];
    argv.extend(options.flags().into_iter().map(String::from));
    argv.push(program(filter));
    argv
}

// Feeds stdin from a thread so large inputs and outputs cannot deadlock on full pipes. Stops jq when it prints
// more than `limit` bytes.
fn run(args: &[String], input: &str, handle: &Handle, limit: usize) -> Output {
    let spawned = Command::new("jq")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return Output::failed(Status::SpawnFailed, format!("failed to run jq: {e}")),
    };
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    handle.attach(child);
    // Dropping `done` wakes the watchdog, which then ends without killing anything.
    let (done, finished) = mpsc::channel::<()>();
    let (watchdog, timeout) = (handle.clone(), handle.timeout);
    let (out_buf, err_buf) = thread::scope(|scope| {
        scope.spawn(move || {
            if finished.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                watchdog.stop(Stop::TimedOut);
            }
        });
        scope.spawn(move || stdin.write_all(input.as_bytes()));
        let err_reader = scope.spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });
        let mut out_buf = Vec::new();
        // One byte more than the limit tells "exactly at it" from "past it".
        let _ = stdout.by_ref().take(limit as u64 + 1).read_to_end(&mut out_buf);
        if out_buf.len() > limit {
            handle.stop(Stop::TooLarge);
        }
        drop(done);
        (out_buf, err_reader.join().unwrap_or_default())
    });
    let child = handle.lock().child.take();
    let exit = child.and_then(|mut c| c.wait().ok()).and_then(|s| s.code());
    let stop = handle.lock().stop;
    match (stop, exit) {
        (Some(Stop::Cancelled), _) => Output::failed(Status::Cancelled, "jq was cancelled".into()),
        (Some(Stop::TimedOut), _) => {
            Output::failed(Status::TimedOut, format!("jq timed out after {}s", timeout.as_secs()))
        }
        (Some(Stop::TooLarge), _) => Output::failed(
            Status::TooLarge,
            format!(
                "jq printed more than {} MiB and was stopped; narrow the filter, for example with limit(...)",
                limit / MIB
            ),
        ),
        (None, exit) => Output {
            status: exit.map_or(Status::Killed, Status::Exited),
            stdout: lossy(out_buf),
            stderr: lossy(err_buf),
        },
    }
}

// The bytes as text, without a copy when they are valid UTF-8 (they nearly always are).
fn lossy(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

// Items of the input: a lone top-level array counts its elements, otherwise the top-level values.
const COUNT_EXPR: &str = r#"if length == 1 and (.[0] | type) == "array" then .[0] | length else length end"#;

// Succeeds iff the input parses; stdout then holds the item count.
pub fn validate(json: &str, handle: &Handle) -> Output {
    run(&["-e".into(), "-s".into(), COUNT_EXPR.into()], json, handle, OUTPUT_FLOOR)
}

pub fn run_filter(json: &str, filter: &str, options: Options, handle: &Handle) -> Output {
    run(&build_argv(filter, options), json, handle, output_limit(json.len()))
}

pub fn pretty(json: &str, slurp: bool, handle: &Handle) -> Output {
    run_filter(json, ".", Options { slurp, color: true, ..Options::default() }, handle)
}

// Every distinct path in the input, as jq-style accessors. Computed in-process from one parse, which is far
// faster than `JQPATHS_EXPR` (that one is the reference and the fallback for input serde_json cannot read but jq
// can, such as `NaN`); the failing jq run is returned as is.
pub fn paths(json: &str, slurp: bool, handle: &Handle) -> Result<Vec<String>, Output> {
    if let Some(result) = native_paths(json, slurp, handle) {
        return result;
    }
    let mut args = vec!["-r".to_string()];
    if slurp {
        args.push("-s".into());
    }
    args.push(JQPATHS_EXPR.into());
    let out = run(&args, json, handle, output_limit(json.len()));
    if !out.ok() {
        return Err(out);
    }
    let mut seen = HashSet::new();
    Ok(out.stdout.lines().filter(|l| seen.insert(*l)).map(str::to_string).collect())
}

// How many nodes are visited between two looks at the handle (a power of two; `is_multiple_of` needs Rust 1.90,
// above our MSRV).
const CANCEL_CHECK_EVERY: usize = 4096;

// None when the input is not something serde_json parses (the caller then asks jq).
fn native_paths(json: &str, slurp: bool, handle: &Handle) -> Option<Result<Vec<String>, Output>> {
    let docs =
        serde_json::Deserializer::from_str(json).into_iter::<Value>().collect::<Result<Vec<_>, _>>().ok()?;
    let docs = if slurp { vec![Value::Array(docs)] } else { docs };
    let (mut seen, mut lines) = (HashSet::new(), Vec::new());
    let mut visited = 0;
    for doc in &docs {
        // As in `JQPATHS_EXPR`: each document's paths are sorted and unique before they are turned into accessors.
        let mut found = BTreeSet::new();
        if !collect_paths(doc, &mut String::new(), &mut found, &mut visited, handle) {
            return Some(Err(Output::failed(Status::Cancelled, "jq was cancelled".into())));
        }
        for path in found {
            let line = format!(".{}", path.replace(".[", "["));
            if !seen.contains(&line) {
                seen.insert(line.clone());
                lines.push(line);
            }
        }
    }
    Some(Ok(lines))
}

// Adds the path of `value` and of everything below it; `at` is the path so far, joined by dots, with array
// indexes as `[]` and keys quoted when they are not plain identifiers. False when the handle was stopped.
fn collect_paths(
    value: &Value,
    at: &mut String,
    found: &mut BTreeSet<String>,
    visited: &mut usize,
    handle: &Handle,
) -> bool {
    *visited += 1;
    if *visited & (CANCEL_CHECK_EVERY - 1) == 0 && handle.stopped() {
        return false;
    }
    if !found.contains(at.as_str()) {
        found.insert(at.clone());
    }
    let before = at.len();
    let mut descend = |segment: &str, child: &Value, at: &mut String| {
        if !at.is_empty() {
            at.push('.');
        }
        at.push_str(segment);
        let more = collect_paths(child, at, found, visited, handle);
        at.truncate(before);
        more
    };
    match value {
        Value::Array(items) => items.iter().all(|item| descend("[]", item, at)),
        Value::Object(map) => map.iter().all(|(key, child)| descend(&path_key(key), child, at)),
        _ => true,
    }
}

// A key as a path segment: bare when it is an identifier, else in quotes (not escaped, as jq's own
// `JQPATHS_EXPR` does).
fn path_key(key: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_';
    if key.chars().all(plain) && !key.starts_with(|c: char| c.is_ascii_digit()) {
        key.to_string()
    } else {
        format!("\"{key}\"")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_line_has_the_flags_but_not_the_colour() {
        assert_eq!(command_line(".a", Options::default()), "jq '.a'");
        let o = Options { raw: true, compact: true, sort_keys: true, slurp: true, color: true };
        assert_eq!(command_line(".a | .b", o), "jq -r -c -S -s '.a | .b'");
        let o = Options { slurp: true, ..Options::default() };
        assert_eq!(command_line(".", o), "jq -s '.'");
    }

    #[test]
    fn the_command_line_is_valid_shell_input() {
        let o = Options::default();
        assert_eq!(command_line(r#"select(.b == "it's")"#, o), r#"jq 'select(.b == "it'\''s")'"#);
        assert_eq!(command_line("''", o), r"jq ''\'''\'''");
        // A filter that starts with a dash would be an option; a leading space makes it the program.
        assert_eq!(command_line("-1", o), "jq ' -1'");
        // Everything else is literal inside single quotes.
        assert_eq!(command_line("\"$HOME\" `x` \\n\n.a", o), "jq '\"$HOME\" `x` \\n\n.a'");
    }

    // The printed command, run by a real shell, does what the filter does here.
    #[test]
    fn a_shell_hands_the_filter_to_jq_unchanged() {
        if !is_available() {
            return;
        }
        let options = Options { compact: true, ..Options::default() };
        let json = r#"{"a":1}"#;
        for filter in ["\"it's\"", "\"a\" + \"'b'\"", "-1", "\"$HOME `id` \\\\ !x\"", ".a\n| . + 1", "''"] {
            let line = format!("printf '%s' '{json}' | {}", command_line(filter, options));
            let shell = Command::new("sh").arg("-c").arg(line).output().expect("sh runs");
            let here = run_filter(json, filter, options, &Handle::default());
            assert_eq!(String::from_utf8_lossy(&shell.stdout), here.stdout, "{filter}");
            assert_eq!(Status::Exited(shell.status.code().unwrap_or(-1)), here.status, "{filter}");
        }
    }

    #[test]
    fn argv_orders_flags_then_filter() {
        let o = Options { raw: true, slurp: true, ..Options::default() };
        assert_eq!(build_argv(".a", o), ["-M", "-r", "-s", ".a"]);
        let o = Options { color: true, compact: true, sort_keys: true, ..Options::default() };
        assert_eq!(build_argv(".", o), ["-C", "-c", "-S", "."]);
    }

    #[test]
    fn a_filter_starting_with_a_dash_is_not_an_option() {
        assert_eq!(build_argv("-1", Options::default()), ["-M", " -1"]);
        if is_available() {
            let out = run_filter("{}", "-h", Options::default(), &Handle::default());
            assert!(!out.stdout.contains("Usage"), "{}", out.stdout);
            assert_eq!(run_filter("5", "-1 + 3", Options::default(), &Handle::default()).stdout, "2\n");
        }
    }

    #[test]
    fn a_never_ending_filter_is_stopped_by_cancel_and_by_timeout() {
        if !is_available() {
            return;
        }
        let handle = Handle::default();
        let canceller = handle.clone();
        let stopper = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            canceller.cancel();
        });
        let out = run_filter("1", "until(false; .)", Options::default(), &handle);
        stopper.join().unwrap();
        assert!(out.cancelled(), "{out:?}");

        let handle = Handle::new(Duration::from_millis(200));
        let out = run_filter("1", "until(false; .)", Options::default(), &handle);
        assert_eq!(out.status, Status::TimedOut);
        assert_eq!(out.stderr, "jq timed out after 0s");

        // A stop requested before the run starts is honoured too.
        let handle = Handle::default();
        handle.cancel();
        assert!(run_filter("1", "until(false; .)", Options::default(), &handle).cancelled());
    }

    #[test]
    fn exit_codes_are_reported() {
        if !is_available() {
            return;
        }
        let out = run_filter("{}", ".a | error(\"boom\")", Options::default(), &Handle::default());
        assert_eq!(out.status, Status::Exited(5));
        assert!(out.stderr.contains("boom"));
    }

    #[test]
    fn validate_and_run_against_real_jq() {
        if !is_available() {
            return;
        }
        assert!(validate("{\"a\":1}", &Handle::default()).ok());
        assert!(!validate("{oops", &Handle::default()).ok());
        let out = run_filter(
            "{\"a\":[1,2]}",
            ".a[]",
            Options { compact: true, ..Options::default() },
            &Handle::default(),
        );
        assert_eq!(out.stdout, "1\n2\n");
    }

    #[test]
    fn validate_counts_items() {
        if !is_available() {
            return;
        }
        for (input, count) in
            [("[1,2,3]", "3"), ("{\"a\":1}", "1"), ("{\"a\":1}\n{\"b\":2}", "2"), ("[]", "0"), ("null", "1")]
        {
            let out = validate(input, &Handle::default());
            assert!(out.ok(), "{input}: {}", out.stderr);
            assert_eq!(out.stdout.trim(), count, "{input}");
        }
    }

    #[test]
    fn paths_are_deduplicated_across_documents() {
        if !is_available() {
            return;
        }
        let got = paths("{\"a\":{\"b\":1}}\n{\"a\":{\"b\":2}}", false, &Handle::default()).unwrap();
        assert!(got.contains(&".a".to_string()));
        assert_eq!(got.iter().filter(|p| p.as_str() == ".a.b").count(), 1);
    }

    // The in-process path list is the one `JQPATHS_EXPR` makes, in the same order.
    #[test]
    fn native_paths_match_the_jq_expression() {
        if !is_available() {
            return;
        }
        let inputs = [
            r#"{"a":{"b":[1,{"c":2}],"d e":null},"7up":1,"x.y":2,"x.[z":3,"":4,"é":5,"q\"r":6}"#,
            r#"[{"a":1},{"a":{"b":2}},[1,[2]]]"#,
            "{\"a\":1}\n{\"b\":{\"a\":[]}}\n[3]\n\"s\"\n5",
            "[]",
            "{}",
            "null",
            "\"just a string\"",
        ];
        for slurp in [false, true] {
            for input in inputs {
                let mut args = vec!["-r".to_string()];
                if slurp {
                    args.push("-s".into());
                }
                args.push(JQPATHS_EXPR.into());
                let out = run(&args, input, &Handle::default(), OUTPUT_FLOOR);
                let mut seen = HashSet::new();
                let want: Vec<String> =
                    out.stdout.lines().filter(|l| seen.insert(*l)).map(str::to_string).collect();
                let got =
                    native_paths(input, slurp, &Handle::default()).expect("parses").expect("not stopped");
                assert_eq!(got, want, "slurp={slurp} input={input}");
            }
        }
    }

    #[test]
    fn input_serde_cannot_read_falls_back_to_jq() {
        if !is_available() {
            return;
        }
        assert!(native_paths("{\"a\": NaN}", false, &Handle::default()).is_none());
        let got = paths("{\"a\": NaN}", false, &Handle::default()).unwrap();
        assert_eq!(got, [".", ".a"]);
    }

    #[test]
    fn a_stopped_handle_ends_the_native_walk() {
        let handle = Handle::default();
        handle.cancel();
        let big = format!("[{}]", vec!["1"; 3 * CANCEL_CHECK_EVERY].join(","));
        let out = paths(&big, false, &handle).unwrap_err();
        assert!(out.cancelled());
    }

    #[test]
    fn the_output_limit_has_a_floor_and_grows_with_the_input() {
        assert_eq!(output_limit(0), OUTPUT_FLOOR);
        assert_eq!(output_limit(OUTPUT_FLOOR), OUTPUT_FLOOR * 8);
    }

    #[test]
    fn a_filter_that_prints_without_end_is_stopped_at_the_limit() {
        if !is_available() {
            return;
        }
        let args = ["-n".to_string(), "range(1000000000)".to_string()];
        let started = std::time::Instant::now();
        let out = run(&args, "", &Handle::default(), 10_000);
        assert_eq!(out.status, Status::TooLarge, "{out:?}");
        assert!(out.stdout.is_empty() && out.stderr.contains("more than 0 MiB"), "{out:?}");
        assert!(started.elapsed() < Duration::from_secs(10), "jq kept running");
    }

    #[test]
    fn output_exactly_at_the_limit_is_kept() {
        if !is_available() {
            return;
        }
        // `"abc"` printed raw is 4 bytes with its newline.
        let args = ["-n".to_string(), "-r".to_string(), "\"abc\"".to_string()];
        assert_eq!(run(&args, "", &Handle::default(), 4).stdout, "abc\n");
        assert_eq!(run(&args, "", &Handle::default(), 3).status, Status::TooLarge);
    }
}
