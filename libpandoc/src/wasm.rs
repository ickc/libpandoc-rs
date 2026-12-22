//! Filters compiled to WebAssembly, run in process by wasmtime.
//!
//! A wasm filter is a pandoc JSON filter built for WASI (`wasm32-wasip1`):
//! a command that reads the document as pandoc's JSON on standard input and
//! writes the new one to standard output, told the output format as its
//! first argument and the rest in the environment, as pandoc tells a JSON
//! filter. A panir filter (`panir::filter`) is one as it is:
//!
//! ```sh
//! cargo build --release --target wasm32-wasip1 --example upper
//! pandocrs -F upper.wasm input.md
//! ```
//!
//! One file runs on every platform, and in the browser beside
//! libpandoc.wasm. It runs sandboxed: no network, the environment variables
//! pandoc gives filters and only those of this process it is given (below),
//! and only the directories it is given: by default
//! none, as a wasm filter is for code you don't trust. `LIBPANDOC_WASM_DIRS`
//! gives every filter some, read-only: directories as `PATH` lists them
//! (`:`, `;` on Windows; unset or empty: none). A program gives one filter
//! its own instead ([`WasmFilter::dirs`], [`WasmFilter::preopen`],
//! [`WasmFilter::no_files`]), whatever the variable says.
//!
//! The filter sees each such directory under its absolute path (`C:\x` as
//! `/c/x` on Windows), its real one too if a link leads to it, and its path
//! relative to the working directory (`.`, `..`, `../common`, `img`; none
//! on another drive), and the working directory as `.` when it lies inside
//! one: so `../common/part.txt`, `here.txt` and absolute names work as for
//! a native filter. The filter's own libc (wasi-libc) matches the beginning
//! of a path against those names, without normalising it:
//! `img/../../common/x` doesn't work, and a leading `./` is not to be
//! relied on (`./../common/x`; `./img/x` when only `img` is given): the
//! same Rust filter drops it built without link-time optimisation and
//! keeps it, so fails, built with `lto = true` (as the examples here are).
//! A symbolic link is refused when it leaves the directory its name is
//! opened through, even into another one given.
//!
//! Limits, which pandoc has for no filter: a timeout (wall-clock time,
//! its calls to pandoc included: each runs with the time the filter has
//! left as its `"timeout"`) and a memory limit (the filter's own memory,
//! at most 4 GiB anyway). None by default, as pandoc; set for every
//! filter by `LIBPANDOC_WASM_TIMEOUT` (seconds, as pandoc-server's
//! `--timeout`) and `LIBPANDOC_WASM_MAX_MEMORY` (bytes, or with `k`, `m`
//! or `g`, as pandoc's `+RTS -M`), or for one by [`WasmFilter::timeout`]
//! and [`WasmFilter::max_memory`]. A filter past either fails.
//!
//! Of the environment it gets the host's own variables, from its
//! conversion (`PANDOC_VERSION`, `PANDOC_READER_OPTIONS`,
//! `PANDOC_WRITER_OPTIONS`, `PANDOC_INPUT_FORMAT`, `PANDOC_OUTPUT_FORMAT`,
//! `PANDOC_SANDBOX`: `true` in the directory sandbox), and by default none
//! of this process's: environment variables configure filters (pandoc-ext's
//! pagebreak reads two of its own), and they also hold tokens and
//! passwords, which a filter run without auditing it is not to have.
//! `LIBPANDOC_WASM_ENV` names some to give every filter, with this
//! process's values: `NAME,NAME` (empty entries skipped; one the process
//! doesn't have is left out; an entry that can't be a name, with `=`, a NUL
//! or white space, is an error naming it). A program gives one filter its
//! own instead ([`WasmFilter::pass_env`] by name, [`WasmFilter::envs`]
//! with values, [`WasmFilter::no_env`]), whatever the variable says. The
//! variable and the process's values are read when the filter runs, as the
//! other `LIBPANDOC_WASM_*` variables are (as in Python and Julia). The host's own
//! names are never a grant's: its value, if it sets one, or none.
//!
//! A filter can't tell a variable not set from one not given, and the host
//! can't see what a filter looks up, so nothing says one was missing. A
//! filter reads its configuration better from the document's metadata,
//! which is in the document for all to see and the same in every host,
//! and takes the environment as an override at most.
//!
//! This is about wasm filters only: pandoc in the directory sandbox, and
//! its Lua filters, get the environment the sandbox gives them, whatever
//! `LIBPANDOC_WASM_ENV` says; filters in Rust and JSON filters (programs)
//! see this process's whole environment.
//!
//! A filter may call pandoc: built with this crate, `libpandoc::read` and
//! the like call this process's pandoc (the imports of `guest.rs`). Those
//! calls are marked `"untrusted": true`, so libpandoc runs
//! them in pandoc's sandbox and refuses options that would read or write
//! files, fetch resources or run programs: the filter gets no more access
//! through pandoc than it has itself. The list is libpandoc's, the same
//! for every host.
//!
//! Compiled code is cached (wasmtime's cache, e.g. `~/.cache/wasmtime`), so
//! only a filter's first run pays for compiling it.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use wasmtime::{Caller, Config, Engine, Linker, Module, ResourceLimiter, Store};
use wasmtime_wasi::cli::{IsTerminal, StdoutStream};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::p2::pipe::MemoryInputPipe;
use wasmtime_wasi::p2::{OutputStream, Pollable, StreamError};
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtxBuilder};

use crate::{BoxError, Conversion, Error, Filter, Output, Result};

/// The engine all wasm filters (and libpandoc.wasm, in a sandbox) share,
/// with wasmtime's cache when it can have one.
pub(crate) fn engine() -> &'static Engine {
    ENGINE.get_or_init(|| {
        let mut config = Config::new();
        config.epoch_interruption(true);
        // libpandoc.wasm's Lua is built with wasm's exception handling
        config.wasm_exceptions(true);
        if let Ok(cache) = wasmtime::Cache::new(wasmtime::CacheConfig::new()) {
            config.cache(Some(cache));
        }
        Engine::new(&config).expect("wasmtime's default configuration")
    })
}

static ENGINE: OnceLock<Engine> = OnceLock::new();

/// Advance the epoch, if wasm ran in this process: a sandboxed conversion
/// with a [`crate::CancelToken`] then looks at it at once (every other
/// store's time limit comes one tick, 10 ms, nearer).
pub(crate) fn interrupt() {
    if let Some(engine) = ENGINE.get() {
        engine.increment_epoch();
    }
}

/// The environment variables setting every filter's limits.
pub const TIMEOUT_VAR: &str = "LIBPANDOC_WASM_TIMEOUT";
pub const MAX_MEMORY_VAR: &str = "LIBPANDOC_WASM_MAX_MEMORY";
/// The environment variable giving every filter directories, read-only.
pub const DIRS_VAR: &str = "LIBPANDOC_WASM_DIRS";
/// The environment variable naming the variables of this process every
/// filter is given.
pub const ENV_VAR: &str = "LIBPANDOC_WASM_ENV";

/// The variables the host sets for a filter (`env`): its own, never a
/// grant's.
const OWN_VARS: [&str; 6] = [
    "PANDOC_VERSION",
    "PANDOC_READER_OPTIONS",
    "PANDOC_WRITER_OPTIONS",
    "PANDOC_INPUT_FORMAT",
    "PANDOC_OUTPUT_FORMAT",
    "PANDOC_SANDBOX",
];

/// How often the engine's epoch advances, once a filter has a timeout.
pub(crate) const TICK: Duration = Duration::from_millis(10);

/// The epoch's clock: a thread advancing it once per [`TICK`] of real time,
/// started by the first filter with a timeout. It counts time, not sleeps:
/// a sleep of 10 ms can last several times that (macOS coalesces timers),
/// which made a 2 s limit last 8 s on a CI runner.
pub(crate) fn ticking() {
    static CLOCK: OnceLock<()> = OnceLock::new();
    CLOCK.get_or_init(|| {
        std::thread::Builder::new()
            .name("wasm-filter-clock".into())
            .spawn(|| {
                let start = Instant::now();
                let mut epoch = 0;
                loop {
                    std::thread::sleep(TICK);
                    let now = start.elapsed().as_nanos() / TICK.as_nanos();
                    while epoch < now {
                        engine().increment_epoch();
                        epoch += 1;
                    }
                }
            })
            .expect("a thread for wasm filters' timeouts");
    });
}

/// A timeout in seconds (`LIBPANDOC_WASM_TIMEOUT`): none if empty or 0.
pub fn parse_timeout(s: &str) -> Result<Option<Duration>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    match s.parse::<f64>() {
        Ok(0.0) => Ok(None),
        Ok(t) if t > 0.0 && t.is_finite() => Ok(seconds(t)),
        _ => Err(format!("{TIMEOUT_VAR}: seconds, not {s:?}")),
    }
}

/// A time limit of `t` seconds (more than 0): none if too long for a
/// [`Duration`] (none in practice; `from_secs_f64` panicked on 1e300).
pub(crate) fn seconds(t: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(t).ok()
}

/// The epoch deadline for a time limit, in ticks (one more, for the tick
/// under way); never past what wasmtime counts to.
pub(crate) fn deadline(t: Option<Duration>) -> u64 {
    t.map_or(u64::MAX / 2, |t| {
        (t.div_duration_f64(TICK).ceil() as u64)
            .saturating_add(1)
            .min(u64::MAX / 2)
    })
}

/// A size in bytes, or with `k`, `m` or `g` (`LIBPANDOC_WASM_MAX_MEMORY`,
/// as pandoc's `+RTS -M`): none if empty or 0.
pub fn parse_memory(s: &str) -> Result<Option<usize>, String> {
    let s = s.trim();
    let (digits, unit) = match s.char_indices().last() {
        Some((i, c)) if c.is_ascii_alphabetic() => (&s[..i], c.to_ascii_lowercase()),
        _ => (s, 'b'),
    };
    let shift = match unit {
        'b' => 0,
        'k' => 10,
        'm' => 20,
        'g' => 30,
        _ => {
            return Err(format!(
                "{MAX_MEMORY_VAR}: bytes, or with k, m or g, not {s:?}"
            ));
        }
    };
    if s.is_empty() {
        return Ok(None);
    }
    digits
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .map(|n| (n > 0).then_some(n))
        .ok_or_else(|| format!("{MAX_MEMORY_VAR}: bytes, or with k, m or g, not {s:?}"))
}

/// The directories `LIBPANDOC_WASM_DIRS` gives (empty entries skipped).
fn env_dirs() -> Vec<Dir> {
    std::env::var_os(DIRS_VAR)
        .map(|v| {
            std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .map(Dir::Host)
                .collect()
        })
        .unwrap_or_default()
}

/// An error if `name` can't be a variable's: empty, or with `=`, a NUL or
/// white space. It shows the name up to an `=` only, as what follows may
/// be a value.
fn check_name(name: &str) -> Result<(), String> {
    let shown = match name.split_once('=') {
        Some((before, _)) => format!("{before}=..."),
        None if name.is_empty() || name.chars().any(|c| c == '\0' || c.is_whitespace()) => {
            name.to_owned()
        }
        None => return Ok(()),
    };
    Err(format!("not a variable's name: {shown:?}"))
}

/// This process's value of the variable `name` (a valid name), if it has
/// one: an error, naming it, if the value isn't UTF-8 (as WASI takes it).
fn process_value(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(v) => Ok(Some(v)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{name}: its value is not UTF-8")),
    }
}

/// Give a filter `name` with `value` (`None`: this process's), in place of the same name given
/// before.
fn grant(env: &mut Vec<(String, Option<String>)>, name: &str, value: Option<String>) {
    env.retain(|(k, _)| k != name);
    env.push((name.to_owned(), value));
}

/// The variables `LIBPANDOC_WASM_ENV` names (`NAME,NAME`, empty entries
/// skipped). An error, naming the variable and the entry, for an entry that can't be
/// a name.
fn env_names() -> Result<Vec<(String, Option<String>)>, String> {
    let Some(list) = std::env::var_os(ENV_VAR) else {
        return Ok(Vec::new());
    };
    let list = list
        .to_str()
        .ok_or_else(|| format!("{ENV_VAR}: not UTF-8"))?;
    let mut env = Vec::new();
    for name in list.split(',').filter(|n| !n.is_empty()) {
        check_name(name).map_err(|e| format!("{ENV_VAR}: {e}"))?;
        grant(&mut env, name, None);
    }
    Ok(env)
}

/// pandoc's version, for PANDOC_VERSION: asked for when a filter is
/// loaded, not while it runs: the first call into pandoc from inside a
/// conversion starts another of pandoc's threads, which takes tens of ms.
fn pandoc_version() -> Option<&'static str> {
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    VERSION
        .get_or_init(|| crate::pandoc_version().ok())
        .as_deref()
}

/// A directory a filter may see: the host's path, the filter's, and
/// whether it may write.
#[derive(Clone, Debug)]
struct Preopen {
    host: PathBuf,
    guest: String,
    writable: bool,
}

/// A directory a filter is given: one of the host's, seen by the names
/// [`seen`] gives it, or one exactly as the program names it.
#[derive(Clone, Debug)]
enum Dir {
    Host(PathBuf),
    Exact(Preopen),
}

/// The names a filter sees the host's directory `dir` by, read-only: its
/// absolute path (as the directory sandbox names it), and its real one if
/// a link leads to it; its path relative to the working directory, from
/// their real paths; and the working directory as `.` if it lies inside.
/// An error, naming it, if it doesn't exist or isn't a directory.
fn seen(dir: &Path) -> Result<Vec<Preopen>, String> {
    use std::io::ErrorKind::{NotADirectory, NotFound};
    match std::fs::metadata(dir) {
        Err(e) if matches!(e.kind(), NotFound | NotADirectory) => {
            return Err(format!("{} does not exist", dir.display()));
        }
        Err(e) => return Err(format!("{}: {e}", dir.display())),
        Ok(m) if !m.is_dir() => return Err(format!("{} is not a directory", dir.display())),
        Ok(_) => {}
    }
    let fail = |e: std::io::Error| format!("{}: {e}", dir.display());
    let real = dir.canonicalize().map_err(fail)?;
    let cwd = std::env::current_dir()
        .and_then(|d| d.canonicalize())
        .map_err(fail)?;
    let read_only = |host: &Path, guest: String| Preopen {
        host: host.to_owned(),
        guest,
        writable: false,
    };
    // (a name that can't be written as WASI's, as a UNC path: left out)
    let absolute = std::path::absolute(dir).map_err(fail)?;
    let mut names: Vec<Preopen> = [&absolute, &real]
        .into_iter()
        .filter_map(|p| crate::sandbox::guest(p).ok())
        .map(|g| read_only(&real, g))
        .collect();
    names.extend(relative(&cwd, &real).map(|r| read_only(&real, r)));
    if real != cwd && cwd.starts_with(&real) {
        names.push(read_only(&cwd, ".".into()));
    }
    Ok(names)
}

/// The path from the directory `from` to `to`, both real paths, with `/`:
/// `.`, `..`, `../common`, `img`; none on another drive, or not UTF-8.
fn relative(from: &Path, to: &Path) -> Option<String> {
    let (from, to): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    if from.first() != to.first() {
        return None;
    }
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts = vec![".."; from.len() - common];
    for c in &to[common..] {
        parts.push(c.as_os_str().to_str()?);
    }
    Some(match parts.is_empty() {
        true => ".".into(),
        false => parts.join("/"),
    })
}

/// A compiled wasm filter.
#[derive(Clone)]
pub struct WasmFilter {
    name: String,
    module: Module,
    // what the program said; `None`: what the environment's variable says
    // when the filter runs
    dirs: Option<Vec<Dir>>,
    /// the variables it is given besides the host's own, each with its
    /// value, or `None` for this process's when it runs
    env: Option<Vec<(String, Option<String>)>>,
    timeout: Option<Option<Duration>>,
    max_memory: Option<Option<usize>>,
    /// where its standard error goes (`None`: this process's)
    stderr: Option<Arc<Stderr>>,
}

/// What is given a filter's standard error.
type Stderr = dyn Fn(&[u8]) + Send + Sync;

/// The limits a run has.
#[derive(Clone, Copy)]
struct Bounds {
    timeout: Option<Duration>,
    max_memory: Option<usize>,
}

impl WasmFilter {
    /// Compile the filter at `path` (or take it from the cache).
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, BoxError> {
        let path = path.as_ref();
        let module = Module::from_file(engine(), path)
            .map_err(|e| format!("{}: not a wasm filter: {e}", path.display()))?;
        Ok(Self::new(path.display().to_string(), module))
    }

    /// Compile a filter from its bytes; `name` is its first argument.
    pub fn from_bytes(name: &str, wasm: &[u8]) -> Result<Self, BoxError> {
        let module =
            Module::new(engine(), wasm).map_err(|e| format!("{name}: not a wasm filter: {e}"))?;
        Ok(Self::new(name.to_owned(), module))
    }

    fn new(name: String, module: Module) -> Self {
        pandoc_version();
        WasmFilter {
            name,
            module,
            dirs: None,
            env: None,
            timeout: None,
            max_memory: None,
            stderr: None,
        }
    }

    /// Give the filter's standard error to `to`, as it writes it (for our
    /// bindings in other languages).
    #[doc(hidden)]
    pub fn stderr_to(mut self, to: impl Fn(&[u8]) + Send + Sync + 'static) -> Self {
        self.stderr = Some(Arc::new(to));
        self
    }

    /// The limits of a run beginning now.
    fn bounds(&self) -> Result<Bounds, String> {
        let var = |k| std::env::var(k).unwrap_or_default();
        Ok(Bounds {
            timeout: match self.timeout {
                Some(t) => t,
                None => parse_timeout(&var(TIMEOUT_VAR))?,
            },
            max_memory: match self.max_memory {
                Some(m) => m,
                None => parse_memory(&var(MAX_MEMORY_VAR))?,
            },
        })
    }

    /// Stop the filter after this long (`None`: never), instead of what
    /// `LIBPANDOC_WASM_TIMEOUT` says.
    pub fn timeout(mut self, timeout: Option<Duration>) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Let the filter's memory grow to this many bytes at most (`None`: as
    /// far as wasm allows, 4 GiB), instead of what
    /// `LIBPANDOC_WASM_MAX_MEMORY` says. It caps what the filter writes to its
    /// standard output, which is kept here until it ends, and to its standard
    /// error, each.
    pub fn max_memory(mut self, bytes: Option<usize>) -> Self {
        self.max_memory = Some(bytes);
        self
    }

    /// Let the filter see these directories of this machine, read-only,
    /// as `LIBPANDOC_WASM_DIRS` gives them (the module's documentation:
    /// under their absolute paths and their paths relative to the working
    /// directory), instead of what the variable says; with those given by
    /// the other calls below. They are looked at when the filter runs: one
    /// that doesn't exist, or isn't a directory, fails it then.
    pub fn dirs<P: Into<PathBuf>>(mut self, dirs: impl IntoIterator<Item = P>) -> Self {
        self.dirs
            .get_or_insert_default()
            .extend(dirs.into_iter().map(|d| Dir::Host(d.into())));
        self
    }

    /// Let the filter see `host` as `guest` exactly (read-only unless
    /// `writable`), instead of what `LIBPANDOC_WASM_DIRS` says; with those
    /// given by the other calls.
    pub fn preopen(mut self, host: impl Into<PathBuf>, guest: &str, writable: bool) -> Self {
        self.dirs.get_or_insert_default().push(Dir::Exact(Preopen {
            host: host.into(),
            guest: guest.into(),
            writable,
        }));
        self
    }

    /// See no directory at all, whatever `LIBPANDOC_WASM_DIRS` says (and
    /// none of those given before).
    pub fn no_files(mut self) -> Self {
        self.dirs = Some(Vec::new());
        self
    }

    /// Give the filter these variables of this process, with their values
    /// when it runs (one the process doesn't have then is left out; one
    /// whose value isn't UTF-8 fails it), instead of those
    /// `LIBPANDOC_WASM_ENV` names; with those given by the other calls
    /// below. An error if a name can't be a variable's (empty, or with `=`,
    /// a NUL or white space).
    pub fn pass_env<S: AsRef<str>>(
        mut self,
        names: impl IntoIterator<Item = S>,
    ) -> Result<Self, BoxError> {
        let env = self.env.get_or_insert_default();
        for name in names {
            let name = name.as_ref();
            check_name(name).map_err(|e| format!("{}: {e}", self.name))?;
            grant(env, name, None);
        }
        Ok(self)
    }

    /// Give the filter these variables with these values, instead of those
    /// `LIBPANDOC_WASM_ENV` names; with those given by the other calls. An
    /// error if a name can't be a variable's, or a value has a NUL.
    pub fn envs<K: AsRef<str>, V: AsRef<str>>(
        mut self,
        vars: impl IntoIterator<Item = (K, V)>,
    ) -> Result<Self, BoxError> {
        let env = self.env.get_or_insert_default();
        for (name, value) in vars {
            let (name, value) = (name.as_ref(), value.as_ref());
            check_name(name).map_err(|e| format!("{}: {e}", self.name))?;
            if value.contains('\0') {
                return Err(format!("{}: {name}: its value has a NUL", self.name).into());
            }
            grant(env, name, Some(value.to_owned()));
        }
        Ok(self)
    }

    /// Give the filter no variable but the host's own, whatever
    /// `LIBPANDOC_WASM_ENV` says (and none of those given before).
    pub fn no_env(mut self) -> Self {
        self.env = Some(Vec::new());
        self
    }

    /// The variables of a run beginning now, with their values.
    fn vars(&self) -> Result<Vec<(String, String)>, String> {
        let names;
        let (given, whose) = match &self.env {
            Some(given) => (given, self.name.as_str()),
            None => {
                names = env_names()?;
                (&names, ENV_VAR)
            }
        };
        let mut env = Vec::new();
        for (name, value) in given {
            let value = match value {
                Some(v) => Some(v.clone()),
                None => process_value(name).map_err(|e| format!("{whose}: {e}"))?,
            };
            env.extend(value.map(|v| (name.clone(), v)));
        }
        Ok(env)
    }

    /// What the filter sees: the program's names as given, the host's
    /// directories by theirs (the first of a name kept).
    fn preopens(&self) -> Result<Vec<Preopen>, String> {
        let mut preopens: Vec<Preopen> = Vec::new();
        for d in self.dirs.clone().unwrap_or_else(env_dirs) {
            let names = match d {
                Dir::Exact(p) => vec![p],
                Dir::Host(h) => seen(&h).map_err(|e| match self.dirs.is_some() {
                    true => format!("{}: {e}", self.name),
                    false => format!("{}: {DIRS_VAR}: {e}", self.name),
                })?,
            };
            for p in names {
                if !preopens.iter().any(|x| x.guest == p.guest) {
                    preopens.push(p);
                }
            }
        }
        Ok(preopens)
    }

    /// Run the filter on a document (pandoc's JSON).
    pub fn run(&self, doc: &[u8], conversion: &Conversion) -> Result<Vec<u8>, BoxError> {
        let preopens = self.preopens()?;
        let bounds = self.bounds()?;
        let vars = self.vars()?;
        let written = Arc::new(Mutex::new(Vec::new()));
        let stdout = Capped::new(bounds.max_memory, {
            let written = written.clone();
            move |b| locked(&written).extend_from_slice(b)
        });
        let stderr = match self.stderr.clone() {
            Some(to) => Capped::new(bounds.max_memory, move |b| to(b)),
            None => Capped::new(bounds.max_memory, |b| {
                // (closed: nowhere to say it)
                let _ = std::io::stderr().write_all(b);
            }),
        };
        let mut wasi = WasiCtxBuilder::new();
        wasi.stdin(MemoryInputPipe::new(doc.to_vec()))
            .stdout(stdout.clone())
            .stderr(stderr.clone())
            .arg(&self.name)
            .arg(conversion.format.as_deref().unwrap_or(""));
        for (k, v) in env(conversion) {
            wasi.env(k, v);
        }
        for (k, v) in &vars {
            if !OWN_VARS.contains(&k.as_str()) {
                wasi.env(k, v);
            }
        }
        for p in &preopens {
            let perms = if p.writable {
                FsPerms::ReadWrite
            } else {
                FsPerms::ReadOnly
            };
            wasi.preopened_dir(&p.host, &p.guest, perms)
                .map_err(|e| format!("{}: {e}", p.host.display()))?;
        }
        let started = Instant::now();
        let host = Host {
            wasi: wasi.build_p1(),
            result: None,
            limits: Limits {
                max_memory: bounds.max_memory,
                refused: false,
            },
            deadline: bounds.timeout.and_then(|t| started.checked_add(t)),
            out_of_time: false,
        };
        let mut store = Store::new(engine(), host);
        store.limiter(|h| &mut h.limits);
        if bounds.timeout.is_some() {
            ticking();
        }
        store.set_epoch_deadline(deadline(bounds.timeout));
        let mut linker: Linker<Host> = Linker::new(engine());
        p1::add_to_linker_sync(&mut linker, |h| &mut h.wasi)?;
        add_libpandoc(&mut linker)?;
        let instance = linker.instantiate(&mut store, &self.module)?;
        let start = instance.get_typed_func::<(), ()>(&mut store, "_start")?;
        let ran = start.call(&mut store, ());
        if store.data().out_of_time {
            // its time ran out in a call to pandoc: stopped, whatever it did
            return Err(self.out_of_time(started, bounds).into());
        }
        for (stream, name) in [(&stdout, "output"), (&stderr, "error")] {
            if let (Some(m), true) = (bounds.max_memory, stream.over()) {
                // (the write that failed ended it)
                return Err(format!(
                    "{}: wrote more than its memory limit ({m} bytes, {MAX_MEMORY_VAR}) to its \
                     standard {name}",
                    self.name
                )
                .into());
            }
        }
        match ran {
            Ok(()) => {}
            Err(e) => match e.downcast_ref::<I32Exit>() {
                Some(I32Exit(0)) => {}
                Some(I32Exit(n)) => {
                    let msg = format!("{} exited with status {n}", self.name);
                    let msg = self.failed(msg, &e, &store, started, bounds, preopens.is_empty());
                    return Err(msg.into());
                }
                None => {
                    let msg = format!("{}: {e}", self.name);
                    let msg = self.failed(msg, &e, &store, started, bounds, preopens.is_empty());
                    return Err(msg.into());
                }
            },
        }
        drop(store);
        Ok(std::mem::take(&mut *locked(&written)))
    }

    /// What a trap means: the limits it was stopped by, if any; else
    /// that it was given no directory, if so (which may be why it failed).
    fn failed(
        &self,
        msg: String,
        e: &wasmtime::Error,
        store: &Store<Host>,
        started: Instant,
        bounds: Bounds,
        no_dirs: bool,
    ) -> String {
        if let (Some(_), Some(wasmtime::Trap::Interrupt)) = (bounds.timeout, e.downcast_ref()) {
            return self.out_of_time(started, bounds);
        }
        if let (Some(m), true) = (bounds.max_memory, store.data().limits.refused) {
            return format!(
                "{}: out of memory, its limit being {m} bytes ({MAX_MEMORY_VAR})",
                self.name
            );
        }
        match (no_dirs, self.dirs.is_some()) {
            (false, _) => msg,
            (true, true) => format!("{msg} (it was given no directory)"),
            (true, false) => format!("{msg} (it was given no directory: {DIRS_VAR})"),
        }
    }

    /// What a filter stopped by its time limit fails with.
    fn out_of_time(&self, started: Instant, bounds: Bounds) -> String {
        format!(
            "{}: stopped after {:.1} s, its time limit ({TIMEOUT_VAR}: {})",
            self.name,
            started.elapsed().as_secs_f64(),
            bounds.timeout.unwrap_or_default().as_secs_f64()
        )
    }

    /// As a filter in a conversion (in a directory sandbox too, it sees its
    /// own directories, not the sandbox's).
    pub fn into_filter<'a>(self) -> Filter<'a> {
        Filter::Wasm(self)
    }
}

/// The environment pandoc gives a JSON filter, as libpandoc does: the host's
/// own variables ([`OWN_VARS`]).
fn env(conversion: &Conversion) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    if let Some(v) = pandoc_version() {
        env.push(("PANDOC_VERSION", v.to_owned()));
    }
    let reader = conversion.reader_options.as_ref().map(Value::to_string);
    env.push((
        "PANDOC_READER_OPTIONS",
        reader.unwrap_or_else(|| "{}".into()),
    ));
    if let Some(w) = &conversion.writer_options {
        env.push(("PANDOC_WRITER_OPTIONS", w.to_string()));
    }
    if let Some(f) = &conversion.input_format {
        env.push(("PANDOC_INPUT_FORMAT", f.clone()));
    }
    if let Some(f) = &conversion.output_format {
        env.push(("PANDOC_OUTPUT_FORMAT", f.clone()));
    }
    if let Some(s) = conversion.sandbox {
        env.push(("PANDOC_SANDBOX", s.to_string()));
    }
    env
}

impl<'a> Filter<'a> {
    /// A wasm filter from a file.
    pub fn wasm(path: impl AsRef<Path>) -> Result<Self, BoxError> {
        Ok(WasmFilter::from_file(path)?.into_filter())
    }
}

/// A filter's instance: its WASI context, the result of its last call to
/// pandoc, its limits, and whether its time ran out in such a call.
struct Host {
    wasi: WasiP1Ctx,
    result: Option<Result<Output>>,
    limits: Limits,
    deadline: Option<Instant>,
    out_of_time: bool,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A filter's standard output or error: what it writes given to a function,
/// up to a limit; the write past it ends the filter.
#[derive(Clone)]
struct Capped(Arc<Mutex<Sink>>);

type Write = dyn FnMut(&[u8]) + Send;

struct Sink {
    left: usize,
    over: bool,
    write: Box<Write>,
}

impl Capped {
    fn new(limit: Option<usize>, write: impl FnMut(&[u8]) + Send + 'static) -> Self {
        Capped(Arc::new(Mutex::new(Sink {
            left: limit.unwrap_or(usize::MAX),
            over: false,
            write: Box::new(write),
        })))
    }

    fn over(&self) -> bool {
        locked(&self.0).over
    }
}

impl StdoutStream for Capped {
    fn p2_stream(&self) -> Box<dyn OutputStream> {
        Box::new(self.clone())
    }

    /// (WASI 0.3's, which no filter here is: nothing is written)
    fn async_stream(&self) -> Box<dyn tokio::io::AsyncWrite + Send + Sync> {
        Box::new(wasmtime_wasi::p2::pipe::MemoryOutputPipe::new(0))
    }
}

impl IsTerminal for Capped {
    fn is_terminal(&self) -> bool {
        false
    }
}

#[wasmtime_wasi::async_trait]
impl Pollable for Capped {
    async fn ready(&mut self) {}
}

impl OutputStream for Capped {
    fn write(&mut self, b: bytes::Bytes) -> std::result::Result<(), StreamError> {
        let mut sink = locked(&self.0);
        if b.len() > sink.left {
            sink.over = true;
            return Err(StreamError::Trap(wasmtime::Error::msg(
                "it wrote more than its limit",
            )));
        }
        if sink.left != usize::MAX {
            sink.left -= b.len();
        }
        (sink.write)(&b);
        Ok(())
    }

    fn flush(&mut self) -> std::result::Result<(), StreamError> {
        Ok(())
    }

    fn check_write(&mut self) -> std::result::Result<usize, StreamError> {
        Ok(1 << 20)
    }
}

/// A filter's memory limit, and whether it was reached.
pub(crate) struct Limits {
    pub(crate) max_memory: Option<usize>,
    pub(crate) refused: bool,
}

impl ResourceLimiter for Limits {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let ok =
            self.max_memory.is_none_or(|m| desired <= m) && maximum.is_none_or(|m| desired <= m);
        self.refused |= !ok;
        Ok(ok)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(maximum.is_none_or(|m| desired <= m))
    }
}

impl Host {
    /// A part of the last result, as `result_len` and `result_read` give it.
    fn part(&self, part: i32) -> Vec<u8> {
        match (&self.result, part) {
            (Some(Ok(o)), 0) => o.bytes.clone(),
            (Some(Ok(o)), 1) => Value::from(o.log.clone()).to_string().into_bytes(),
            (Some(Err(e)), 2) => e.kind.clone().into_bytes(),
            (Some(Err(e)), 3) => e.message.clone().into_bytes(),
            _ => Vec::new(),
        }
    }
}

type Ctx<'a> = Caller<'a, Host>;

fn memory(c: &mut Ctx) -> wasmtime::Result<wasmtime::Memory> {
    c.get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| wasmtime::Error::msg("the filter exports no memory"))
}

fn bytes(c: &mut Ctx, ptr: u32, len: u32) -> wasmtime::Result<Vec<u8>> {
    let mut v = vec![0; len as usize];
    memory(c)?.read(&mut *c, ptr as usize, &mut v)?;
    Ok(v)
}

fn json(c: &mut Ctx, ptr: u32, len: u32) -> wasmtime::Result<Result<Value>> {
    let b = bytes(c, ptr, len)?;
    Ok(serde_json::from_slice(&b).map_err(|e| Error::new("PandocOptionError", e.to_string())))
}

/// Keep a call's result for the filter to read; its status. A call that
/// ends past the filter's time limit ends the filter.
fn answer(c: &mut Ctx, r: Result<Output>) -> i32 {
    let h = c.data_mut();
    h.out_of_time |= h.deadline.is_some_and(|d| Instant::now() >= d);
    let status = r.is_err() as i32;
    h.result = Some(r);
    status
}

/// The time the filter has left, if it has a limit: refused once there is
/// none.
fn time_left(c: &mut Ctx) -> Result<Option<Duration>> {
    let Some(deadline) = c.data().deadline else {
        return Ok(None);
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        c.data_mut().out_of_time = true;
        return Err(Error::new(
            Error::TIMEOUT,
            "the filter's time limit is reached",
        ));
    }
    Ok(Some(left))
}

/// Options a filter gives pandoc, within its time: their `"timeout"` the
/// time it has left, or its own if shorter.
fn within(options: Value, left: Option<Duration>) -> Result<Value> {
    let mut o = untrusted(options)?;
    if let Some(left) = left {
        let left = left.as_secs_f64();
        let own = o.get("timeout").and_then(Value::as_f64);
        if !own.is_some_and(|t| t > 0.0 && t < left) {
            o["timeout"] = left.into();
        }
    }
    Ok(o)
}

/// The `libpandoc` imports (see `guest.rs`), on this process's pandoc.
fn add_libpandoc(linker: &mut Linker<Host>) -> wasmtime::Result<()> {
    linker.func_wrap(
        "libpandoc",
        "convert",
        |mut c: Ctx, o: u32, ol: u32, i: u32, il: u32, has: i32| {
            let options = json(&mut c, o, ol)?;
            let input = (has != 0).then(|| bytes(&mut c, i, il)).transpose()?;
            let left = time_left(&mut c);
            let r = options.and_then(|o| {
                let o = within(o, left?)?;
                let input = input.ok_or_else(|| {
                    Error::new("PandocOptionError", "a wasm filter gives convert its input")
                })?;
                crate::backend::convert(&o.to_string(), Some(&input))
            });
            Ok(answer(&mut c, r))
        },
    )?;
    linker.func_wrap("libpandoc", "read_many", |mut c: Ctx, p: u32, l: u32| {
        let left = time_left(&mut c);
        let r = json(&mut c, p, l)?.and_then(|mut req| {
            if !req.is_object() {
                return Err(refused("a request that isn't an object"));
            }
            let options = req
                .get("options")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            req["options"] = within(options, left?)?;
            crate::backend::read_many(&req.to_string())
        });
        Ok(answer(&mut c, r))
    })?;
    linker.func_wrap("libpandoc", "query", |mut c: Ctx, p: u32, l: u32| {
        let left = time_left(&mut c);
        let r = json(&mut c, p, l)?
            .and_then(|q| left.and(untrusted(q)))
            .and_then(|q| crate::backend::query(&q.to_string()));
        Ok(answer(&mut c, r))
    })?;
    linker.func_wrap("libpandoc", "result_len", |c: Ctx, part: i32| {
        c.data().part(part).len() as u32
    })?;
    linker.func_wrap(
        "libpandoc",
        "result_read",
        |mut c: Ctx, part: i32, to: u32| -> wasmtime::Result<()> {
            let data = c.data().part(part);
            memory(&mut c)?.write(&mut c, to as usize, &data)?;
            Ok(())
        },
    )?;
    Ok(())
}

/// What a filter gives pandoc (options, or a query), marked
/// `"untrusted": true` for libpandoc to check: it accepts only what reads
/// and writes no files, fetches nothing and runs nothing, and turns on
/// pandoc's sandbox (libpandoc's `LibPandoc.Untrusted`, which every host
/// shares). Written over whatever the filter wrote, so that it can't name
/// a cancel token there (its calls stop with the conversion they run in).
fn untrusted(what: Value) -> Result<Value> {
    crate::untrusted(what, None)
}

fn refused(what: impl std::fmt::Display) -> Error {
    Error::new(
        "PandocOptionError",
        format!("not allowed for untrusted code: {what}"),
    )
}
