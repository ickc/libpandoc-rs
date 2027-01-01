//! Conversions in a directory sandbox: the whole of pandoc runs inside
//! libpandoc.wasm (pandoc built for WebAssembly), under wasmtime, which
//! gives it the directories the caller lists and nothing else, as a
//! container's mounts do.
//!
//! The setting: `"sandbox": {"read": [dirs], "write": [dirs]}` in a
//! conversion's options ([`crate::convert`], [`crate::convert_with`]), with
//! if given `"timeout"` (seconds) and `"max-memory"` (bytes) for this
//! conversion alone, or
//! `LIBPANDOC_SANDBOX=dir:dir` and `LIBPANDOC_SANDBOX_WRITE=dir:dir` (`;`
//! on Windows) for the argument forms ([`crate::convert_args`],
//! [`crate::main`]). `"sandbox": true` keeps meaning pandoc's own sandbox
//! in the native library.
//!
//! What the module sees:
//!
//! - each listed directory at its own absolute path (on Windows `C:\x` is
//!   `/c/x`), read-only, or writable if in the write list;
//! - nothing else: not the user data directory, not `PANDOC_DATA_DIRS`,
//!   unless the caller lists them (pandoc inside then finds them where it
//!   looks);
//! - a private, writable temporary directory (libpandoc's temporary
//!   files), removed after;
//! - as its working directory, the process's, if that is inside a listed
//!   directory (else an empty one: relative names find nothing);
//! - no network (libpandoc.wasm is built without HTTP), no programs.
//!
//! The options and arguments go to pandoc untouched: what they name must
//! be inside the listed directories, as for the document. Lua filters run
//! inside; filters that are programs (JSON filters) fail, as a PDF engine
//! does; wasm filters and callbacks (given to [`crate::convert_with`] or
//! [`crate::main`]) run in this process, a wasm filter seeing its own
//! directories (none by default: [`crate::wasm`]), not these. They are told that the conversion is sandboxed (their
//! conversion's `sandbox`, a wasm filter's `PANDOC_SANDBOX`: true, where
//! the module tells of pandoc's own sandbox only), so that what they read
//! through pandoc is read in its sandbox. [`crate::main`] is the module's
//! pandoc command (its `pandoc_main`), on this process's standard input,
//! output and error. Limits: `LIBPANDOC_WASM_TIMEOUT` and
//! `LIBPANDOC_WASM_MAX_MEMORY` (or the sandbox's `"timeout"` and
//! `"max-memory"`), as for wasm filters (wasm32's 4 GiB at most anyway),
//! counted from the module's start, not its compilation. A
//! [`crate::CancelToken`] (`"cancel-token"`, or with untrusted options
//! `"untrusted": {"cancel-token": N}`) stops the module from outside, as
//! the time limit does.
//!
//! The module: `$LIBPANDOC_WASM`, else one a binding gave, else the one
//! installed with the running program (`share/libpandoc/libpandoc.wasm`
//! beside the `bin` it is in: `module_beside`), else the one libpandoc-sys
//! found or downloaded at build time. Never one of the working directory,
//! `PATH` or a conda environment's variable: the module is the sandbox.
//! Compiled once (seconds to a minute, and about
//! 7 GB of memory meanwhile), into a file of this user's cache that each
//! process maps (`module`); one process compiles it at a time, others wait
//! and map what it wrote. [`crate::prepare_sandbox`] does it ahead of the
//! first conversion (in a process of its own, so that the memory goes with
//! it), [`crate::sandbox_prepared`] says whether it is needed.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::io::Write;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf, Prefix};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;
use wasmtime::{Caller, InstancePre, Linker, Module, Store, Trap, UpdateDeadline};
use wasmtime_wasi::p1::{self, WasiP1Ctx};
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtxBuilder};

use crate::wasm::{
    Limits, MAX_MEMORY_VAR, TIMEOUT_VAR, deadline, engine, parse_memory, parse_timeout, seconds,
    ticking,
};
use crate::{Callback, Callbacks, Error, Hook, Output, Raw, Result};

/// The environment variables setting the sandbox for the argument forms.
pub(crate) const READ_VAR: &str = "LIBPANDOC_SANDBOX";
pub(crate) const WRITE_VAR: &str = "LIBPANDOC_SANDBOX_WRITE";
/// The environment variable naming libpandoc.wasm.
pub(crate) const WASM_VAR: &str = "LIBPANDOC_WASM";
/// The environment variable naming a directory of libpandoc.wasm compiled
/// ahead (`<module's SHA-256>.cwasm`), looked in before the user's cache:
/// an application's own, shipped with it ([`shipped`]).
pub(crate) const COMPILED_VAR: &str = "LIBPANDOC_COMPILED_DIR";

/// The host's own directories in the module: the private temporary
/// directory, and an empty one, read-only, as the working directory when
/// the process's isn't mounted (pandoc's command needs one: it makes sure
/// `.` exists before writing to standard output).
const OWN: &str = "/.libpandoc";
const TMP: &str = "/.libpandoc/tmp";
const NOWHERE: &str = "/.libpandoc/nowhere";

fn refused(msg: impl Into<String>) -> Error {
    Error::new("PandocOptionError", msg)
}

/// A sandbox: the directories to read, those to write (and read), and its
/// own limits if it gives them (`Some(None)`: none), else the environment's.
#[derive(Debug, Default)]
pub(crate) struct Dirs {
    pub(crate) read: Vec<PathBuf>,
    pub(crate) write: Vec<PathBuf>,
    pub(crate) timeout: Option<Option<Duration>>,
    pub(crate) max_memory: Option<Option<usize>>,
}

impl Dirs {
    /// The limits: the sandbox's, else the environment's.
    fn limits(&self) -> Result<(Option<Duration>, Option<usize>)> {
        let var = |k| std::env::var(k).unwrap_or_default();
        Ok((
            match self.timeout {
                Some(t) => t,
                None => parse_timeout(&var(TIMEOUT_VAR)).map_err(refused)?,
            },
            match self.max_memory {
                Some(m) => m,
                None => parse_memory(&var(MAX_MEMORY_VAR)).map_err(refused)?,
            },
        ))
    }

    /// Where the time limit was given, for its error.
    fn timeout_given(&self) -> &'static str {
        match self.timeout {
            Some(_) => "the sandbox's \"timeout\"",
            None => TIMEOUT_VAR,
        }
    }

    /// Where the memory limit was given, for its error.
    fn max_memory_given(&self) -> &'static str {
        match self.max_memory {
            Some(_) => "the sandbox's \"max-memory\"",
            None => MAX_MEMORY_VAR,
        }
    }
}

/// The sandbox of `"sandbox": {"read": [...], "write": [...], "timeout": s,
/// "max-memory": bytes}`, if the options have one. The limits are a wasm
/// filter's: 0 or more (0: none), seconds a number, bytes an integer.
pub(crate) fn from_options(options: &Value) -> Result<Option<Dirs>> {
    let Some(Value::Object(s)) = options.get("sandbox") else {
        return Ok(None);
    };
    let mut dirs = Dirs::default();
    for (k, v) in s {
        let list = match k.as_str() {
            "read" => &mut dirs.read,
            "write" => &mut dirs.write,
            "timeout" => {
                let t = v.as_f64().filter(|t| *t >= 0.0).ok_or_else(|| {
                    refused(format!(
                        "sandbox: \"timeout\": seconds, 0 or more (0: no limit), not {v}"
                    ))
                })?;
                dirs.timeout = Some(seconds(t).filter(|_| t > 0.0));
                continue;
            }
            "max-memory" => {
                let n = v.as_u64().ok_or_else(|| {
                    refused(format!(
                        "sandbox: \"max-memory\": bytes, 0 or more (0: no limit), not {v}"
                    ))
                })?;
                // (more than a usize holds: none in practice)
                dirs.max_memory = Some((n > 0).then(|| usize::try_from(n).unwrap_or(usize::MAX)));
                continue;
            }
            _ => {
                return Err(refused(format!(
                    "sandbox: {k:?}: only \"read\", \"write\", \"timeout\" and \"max-memory\""
                )));
            }
        };
        *list = v
            .as_array()
            .and_then(|ds| ds.iter().map(|d| d.as_str().map(PathBuf::from)).collect())
            .ok_or_else(|| refused(format!("sandbox: {k:?} lists directories as strings")))?;
    }
    Ok(Some(dirs))
}

/// The directories of `LIBPANDOC_SANDBOX` and `LIBPANDOC_SANDBOX_WRITE`,
/// if either is set (set but empty: no directory; empty entries are
/// skipped).
pub(crate) fn from_env() -> Result<Option<Dirs>> {
    let var = |k| {
        std::env::var_os(k).map(|v| {
            std::env::split_paths(&v)
                .filter(|p| !p.as_os_str().is_empty())
                .collect()
        })
    };
    Ok(match (var(READ_VAR), var(WRITE_VAR)) {
        (None, None) => None,
        (r, w) => Some(Dirs {
            read: r.unwrap_or_default(),
            write: w.unwrap_or_default(),
            ..Dirs::default()
        }),
    })
}

// ---------------------------------------------------------------------------
// The mounts

/// An absolute host path as the module names it: `/` and its normal
/// components (`C:\x` is `/c/x`); a wasm filter's directories too.
pub(crate) fn guest(p: &Path) -> Result<String> {
    let mut parts: Vec<String> = Vec::new();
    for c in p.components() {
        match c {
            Component::Prefix(pre) => match pre.kind() {
                Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                    parts.push((d as char).to_ascii_lowercase().into())
                }
                _ => {
                    return Err(refused(format!(
                        "{}: not supported in a sandbox",
                        p.display()
                    )));
                }
            },
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(s) => parts.push(
                s.to_str()
                    .ok_or_else(|| refused(format!("{}: not UTF-8", p.display())))?
                    .to_owned(),
            ),
        }
    }
    Ok(format!("/{}", parts.join("/")))
}

/// Whether the module's path `p` is `dir` or inside it.
fn within(p: &str, dir: &str) -> bool {
    dir == "/" || p == dir || p.strip_prefix(dir).is_some_and(|r| r.starts_with('/'))
}

/// A private directory of this host's, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self> {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let dir = std::env::temp_dir().join(format!(
            "libpandoc-sandbox-{}-{n}-{nanos}",
            std::process::id()
        ));
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&dir)
            .map_err(|e| Error::new("PandocIOError", format!("{}: {e}", dir.display())))?;
        let made = TempDir(dir);
        for d in ["tmp", "nowhere"] {
            b.create(made.0.join(d))
                .map_err(|e| Error::new("PandocIOError", format!("{}: {e}", made.0.display())))?;
        }
        Ok(made)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A directory the module sees: the host's, the module's name for it,
/// and whether it may write there.
struct Mount {
    host: PathBuf,
    guest: String,
    writable: bool,
}

/// What one conversion's module sees.
struct Mounts {
    tmp: TempDir,
    mounts: Vec<Mount>,
    env: Vec<(&'static str, String)>,
    /// the working directory, as the module names it
    cwd: String,
    /// whether it is inside a mount: Some(writable)
    cwd_mounted: Option<bool>,
}

impl Mounts {
    fn new(dirs: &Dirs) -> Result<Self> {
        let mut m = Mounts {
            tmp: TempDir::new()?,
            mounts: Vec::new(),
            env: vec![("TMPDIR", TMP.into())],
            cwd: String::new(),
            cwd_mounted: None,
        };
        // pandoc's own way to a reproducible docx, odt or epub (the time it
        // stamps); nothing else of the environment goes in
        if let Ok(v) = std::env::var("SOURCE_DATE_EPOCH") {
            m.env.push(("SOURCE_DATE_EPOCH", v));
        }
        for d in &dirs.read {
            m.add(d, false)?;
        }
        for d in &dirs.write {
            m.add(d, true)?;
        }
        // The user data directory and pandoc 3.14's PANDOC_DATA_DIRS are
        // not mounted by themselves: pandoc inside finds them only if the
        // caller lists them, and is told where they are only then.
        if let Some(d) = default_data_dir() {
            let d = std::path::absolute(&d).map_err(|e| io(&d, e))?;
            if m.mounted(&d)? {
                let var = match d.file_name() {
                    Some(n) if n == ".pandoc" => "HOME",
                    _ => "XDG_DATA_HOME",
                };
                m.env.push((var, guest(d.parent().unwrap_or(&d))?));
            }
        }
        if let Some(v) = std::env::var_os("PANDOC_DATA_DIRS") {
            // (by their names inside, `:`-separated, as pandoc in wasm reads it)
            let mut inside = Vec::new();
            for d in std::env::split_paths(&v).filter(|d| d.is_absolute() && d.is_dir()) {
                if m.mounted(&d)? {
                    inside.push(guest(&d)?);
                }
            }
            if !inside.is_empty() {
                m.env.push(("PANDOC_DATA_DIRS", inside.join(":")));
            }
        }
        let here = std::env::current_dir().map_err(|e| io(Path::new("."), e))?;
        m.cwd = guest(&here.canonicalize().unwrap_or(here))?;
        m.cwd_mounted = m
            .mounts
            .iter()
            .filter(|x| within(&m.cwd, &x.guest))
            .max_by_key(|x| x.guest.len())
            .map(|x| x.writable);
        Ok(m)
    }

    /// What a failure says when the working directory isn't mounted.
    fn note(&self) -> Option<String> {
        self.cwd_mounted.is_none().then(|| {
            format!(
                "(the working directory, {}, is not in the sandbox: relative names find nothing)",
                self.cwd
            )
        })
    }

    /// Whether `dir` is inside a directory the caller listed.
    fn mounted(&self, dir: &Path) -> Result<bool> {
        let real = guest(&dir.canonicalize().unwrap_or(dir.to_path_buf()))?;
        let named = guest(dir)?;
        Ok(self
            .mounts
            .iter()
            .any(|x| within(&real, &x.guest) || within(&named, &x.guest)))
    }

    /// A directory at its own absolute path (its real one, and as named if
    /// that differs, as macOS's `/tmp` for `/private/tmp`); writable if
    /// listed so anywhere.
    fn add(&mut self, dir: &Path, writable: bool) -> Result<()> {
        let real = dir
            .canonicalize()
            .map_err(|e| refused(format!("sandbox: {}: {e}", dir.display())))?;
        if !real.is_dir() {
            return Err(refused(format!(
                "sandbox: {}: not a directory",
                dir.display()
            )));
        }
        let named = std::path::absolute(dir).map_err(|e| io(dir, e))?;
        for g in [guest(&real)?, guest(&named)?] {
            if within(&g, OWN) {
                return Err(refused(format!("sandbox: {}: reserved", dir.display())));
            }
            match self.mounts.iter_mut().find(|x| x.guest == g) {
                Some(x) => x.writable |= writable,
                None => self.mounts.push(Mount {
                    host: real.clone(),
                    guest: g,
                    writable,
                }),
            }
        }
        Ok(())
    }
}

fn io(p: &Path, e: std::io::Error) -> Error {
    Error::new("PandocIOError", format!("{}: {e}", p.display()))
}

/// pandoc's default user data directory, if it exists: `$XDG_DATA_HOME/pandoc`
/// (`~/.local/share/pandoc`), else `~/.pandoc`; `%APPDATA%\pandoc` on
/// Windows.
fn default_data_dir() -> Option<PathBuf> {
    let var = |k| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        return var("APPDATA")
            .map(|d| d.join("pandoc"))
            .filter(|d| d.is_dir());
    }
    let home = var("HOME");
    let xdg = var("XDG_DATA_HOME")
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")))
        .map(|d| d.join("pandoc"));
    let legacy = home.map(|h| h.join(".pandoc"));
    xdg.filter(|d| d.is_dir()).or(legacy.filter(|d| d.is_dir()))
}

// ---------------------------------------------------------------------------
// Filters run here, on the calling thread

/// The context a callback is given, told that the conversion is sandboxed:
/// the module tells only of pandoc's own sandbox, and a filter here runs
/// outside it, so that what it reads through pandoc is read in pandoc's
/// sandbox. (A wasm filter sees its own directories, not the sandbox's: the
/// filter's list and the document's are different lists.)
fn told(context: &[u8]) -> Vec<u8> {
    let mut c: Value = serde_json::from_slice(context).unwrap_or_default();
    if !c.is_object() {
        c = Value::Object(Default::default());
    }
    c["sandbox"] = true.into();
    c.to_string().into_bytes()
}

// ---------------------------------------------------------------------------
// The module

/// The modules loaded, by path (one, unless `$LIBPANDOC_WASM` changes), each
/// for the rest of the process. One that failed to load is tried again.
static LOADED: Mutex<BTreeMap<PathBuf, &'static InstancePre<Host>>> = Mutex::new(BTreeMap::new());

fn instances() -> MutexGuard<'static, BTreeMap<PathBuf, &'static InstancePre<Host>>> {
    LOADED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The module, loaded once per process (`module`); a call made meanwhile
/// waits for it.
fn instance_pre() -> Result<&'static InstancePre<Host>> {
    let load = |path: &Path| -> Result<InstancePre<Host>, String> {
        let module = module(path)?;
        let mut linker: Linker<Host> = Linker::new(engine());
        p1::add_to_linker_sync(&mut linker, |h| &mut h.wasi).map_err(|e| e.to_string())?;
        linker
            .func_wrap("libpandoc", "filter", filter_import)
            .map_err(|e| e.to_string())?;
        linker
            .instantiate_pre(&module)
            .map_err(|e| format!("{}: not libpandoc.wasm: {e}", path.display()))
    };
    let failed = |e| Error::new("PandocAppError", e);
    let path = wasm_path().map_err(failed)?;
    let mut loaded = instances();
    if let Some(pre) = loaded.get(&path) {
        return Ok(pre);
    }
    let pre: &'static InstancePre<Host> = Box::leak(Box::new(load(&path).map_err(failed)?));
    loaded.insert(path, pre);
    Ok(pre)
}

/// The module a binding downloaded, used when `$LIBPANDOC_WASM` names none.
static GIVEN: Mutex<Option<PathBuf>> = Mutex::new(None);

pub(crate) fn give_wasm(path: PathBuf) {
    *GIVEN.lock().unwrap_or_else(PoisonError::into_inner) = Some(path);
}

/// libpandoc.wasm of the installation holding the program `exe`:
/// `share/libpandoc/` beside the `bin` it is in (a conda or pixi
/// environment's prefix, `/usr`, an unpacked release). On `windows` also,
/// for a program in a conda environment's `Library\bin`, the environment's
/// own `share`, where a package for every platform installs. A program in
/// any other folder has no installation to look in.
fn module_beside(exe: &Path, windows: bool) -> Option<PathBuf> {
    let named = |dir: &Path, name: &str| {
        dir.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
    };
    let bin = exe.parent().filter(|d| named(d, "bin"))?;
    let root = bin.parent()?;
    let environment = root.parent().filter(|_| windows && named(root, "Library"));
    [Some(root), environment]
        .into_iter()
        .flatten()
        .map(|r| r.join("share").join("libpandoc").join("libpandoc.wasm"))
        .find(|m| m.is_file())
}

/// [`module_beside`] the running program (resolved: one started through a
/// link is where it really is).
fn installed_module() -> Option<PathBuf> {
    let exe = std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .ok()?;
    module_beside(&exe, cfg!(windows))
}

/// libpandoc.wasm: `$LIBPANDOC_WASM`, else the one given ([`give_wasm`]),
/// else the program's installation's, else the one libpandoc-sys found.
fn wasm_path() -> Result<PathBuf, String> {
    std::env::var_os(WASM_VAR)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| GIVEN.lock().unwrap_or_else(PoisonError::into_inner).clone())
        .or_else(installed_module)
        .or(option_env!("LIBPANDOC_WASM_BUILT").map(PathBuf::from))
        .ok_or_else(|| {
            format!(
                "a sandbox runs pandoc in libpandoc.wasm, and there is none: \
                 set {WASM_VAR}, install it as share/libpandoc/libpandoc.wasm beside the \
                 program's bin, or build with libpandoc-sys's `download` feature"
            )
        })
}

/// libpandoc.wasm compiled. The compiled code (about 430 MB) is mapped from
/// a file in this user's cache, `libpandoc/compiled/<module's hash>-<engine's>.cwasm`,
/// written by this function: only the pages pandoc runs are read into
/// memory, they are shared by every process using it, and loading takes tens
/// of milliseconds. Without that file, the module is compiled ([`compile`]),
/// by one process at a time: the file's lock (`.lock` beside it) is taken
/// first, and a process that waited for it maps what the other wrote. The
/// file is written whole, then mapped. Without a cache directory, or if
/// writing fails, the module is compiled into memory alone, as each process
/// then does.
///
/// First, if `$LIBPANDOC_COMPILED_DIR` is set, the module compiled ahead in
/// that directory is mapped ([`shipped`]); refused or missing, it is said on
/// standard error and the rest goes as above.
fn module(path: &Path) -> Result<Module, String> {
    let wasm = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(dir) = compiled_dir()
        && let Some(m) = shipped(&dir, &wasm, true)
    {
        return Ok(m);
    }
    let Some(file) = cache_dir().map(|d| d.join(compiled_name(&wasm))) else {
        return in_memory(compile(&wasm, path)?);
    };
    if let Some(m) = mapped(&file) {
        return Ok(m);
    }
    // (none to be had, as on a file system without locks: compiled all the
    // same, possibly by two processes at once)
    let _lock = lock(&file);
    if let Some(m) = mapped(&file) {
        return Ok(m);
    }
    let bytes = compile(&wasm, path)?;
    if write_whole(&file, &bytes).is_ok()
        && let Some(m) = mapped(&file)
    {
        return Ok(m);
    }
    in_memory(bytes)
}

/// The compiled file mapped, if it is there and wasmtime takes it (made by
/// this version, with this engine's settings); marked used.
fn mapped(file: &Path) -> Option<Module> {
    if !file.is_file() {
        return None;
    }
    // SAFETY: the file is one `module` wrote (from `precompile_module`,
    // written whole under another name, then renamed into place, never
    // changed after), in a directory of this user's own that only they can
    // write, as wasmtime's own cache trusts its files; anyone who can
    // change it can run code as this user already. wasmtime checks that it
    // was made by this version with this engine's settings, and refuses it
    // otherwise (then it is made again).
    let m = unsafe { Module::deserialize_file(engine(), file) }.ok()?;
    prune(file);
    Some(m)
}

/// `$LIBPANDOC_COMPILED_DIR`, if set.
fn compiled_dir() -> Option<PathBuf> {
    std::env::var_os(COMPILED_VAR)
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
}

/// The module compiled ahead for `wasm` in `dir` (`<wasm's SHA-256>.cwasm`,
/// as `precompile_module` makes it: an application's, made when it was
/// built by the same libpandoc and wasmtime), mapped read-only: never
/// written, never marked used, never removed. The name ties it to this
/// libpandoc.wasm; wasmtime refuses it if another version or other settings
/// made it, or if it needs a feature this processor lacks (it is not named
/// by the engine's hash, which counts the features this processor has, so
/// that one file serves every processor of an architecture that has what it
/// was compiled for). None if it is not there or is refused, said on
/// standard error when `say`.
fn shipped(dir: &Path, wasm: &[u8], say: bool) -> Option<Module> {
    let file = dir.join(format!("{}.cwasm", wasm_hash(wasm)));
    if !file.is_file() {
        if say {
            eprintln!(
                "libpandoc: no {} (libpandoc.wasm compiled ahead): compiled for this user instead",
                file.display()
            );
        }
        return None;
    }
    // SAFETY: the directory is one the program running libpandoc names as
    // its own (an application's bundle, signed with it): what is in it is
    // trusted as that program's own code is, and anyone who can change it
    // can change the program. wasmtime checks that it was made by this
    // version with compatible settings and refuses it otherwise.
    match unsafe { Module::deserialize_file(engine(), &file) } {
        Ok(m) => Some(m),
        Err(e) => {
            if say {
                eprintln!(
                    "libpandoc: {} not taken ({e}): compiled for this user instead",
                    file.display()
                );
            }
            None
        }
    }
}

/// The module from what [`compile`] gave, copied into memory of its own.
fn in_memory(bytes: Vec<u8>) -> Result<Module, String> {
    // SAFETY: made just now by `precompile_module`, with this engine.
    unsafe { Module::deserialize(engine(), &bytes) }.map_err(|e| e.to_string())
}

/// How many threads compile libpandoc.wasm, at most. Measured (wasmtime
/// 50, 650,000 functions, a 16-core, 32-thread machine): 8 threads 11 to
/// 14 s, 16 threads 10 to 16 s, 32 threads (wasmtime's default there) 18
/// to 22 s and six times the processor time; 4 threads 18 s, 1 thread 55
/// s. The memory is the same whatever the number (about 7 GB: wasmtime
/// holds every function compiled until it links them), and so are the
/// bytes made.
const COMPILE_THREADS: usize = 8;

/// libpandoc.wasm compiled, as wasmtime serialises it (never through
/// wasmtime's own cache: the file `module` writes is the only copy kept),
/// on at most [`COMPILE_THREADS`] threads.
///
/// The pool is waited for from a thread of its own, which the caller joins.
/// A caller that is a rayon worker (an application converting pages in
/// parallel) would otherwise, waiting in `install`, run other jobs of its
/// own pool meanwhile; one converting in the sandbox waits on the module
/// this very thread is loading, for ever. Nor is rayon's global pool used
/// when this one cannot be built: its workers may all be such conversions,
/// waiting.
fn compile(wasm: &[u8], path: &Path) -> Result<Vec<u8>, String> {
    let n = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(COMPILE_THREADS);
    let no_threads =
        |e: &dyn std::fmt::Display| format!("{}: no threads to compile it on: {e}", path.display());
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(n)
        .thread_name(|i| format!("libpandoc-compile-{i}"))
        .build()
        .map_err(|e| no_threads(&e))?;
    // (wasmtime's parallel compilation runs in the pool it is called in)
    let made = std::thread::scope(|s| {
        std::thread::Builder::new()
            .name("libpandoc-compile".into())
            .spawn_scoped(s, || pool.install(|| engine().precompile_module(wasm)))
            .map(|t| t.join().unwrap_or_else(|p| panic::resume_unwind(p)))
    })
    .map_err(|e| no_threads(&e))?;
    made.map_err(|e| format!("{}: not libpandoc.wasm: {e}", path.display()))
}

/// The lock of the compiled file `file` (`.lock` beside it), taken: waits
/// while another process holds it. None if it cannot be had.
fn lock(file: &Path) -> Option<std::fs::File> {
    let f = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("lock"))
        .ok()?;
    f.lock().ok()?;
    // (used now: `prune` leaves it)
    let _ = f.set_modified(std::time::SystemTime::now());
    Some(f)
}

/// Whether libpandoc.wasm is compiled for this process already, or its
/// compiled file is there to map (the first conversion in a sandbox then
/// takes tens of milliseconds, not a compilation's seconds and memory).
pub(crate) fn prepared() -> bool {
    let Ok(path) = wasm_path() else { return false };
    // (not waiting for one being loaded: that one isn't prepared)
    if LOADED.try_lock().is_ok_and(|l| l.contains_key(&path)) {
        return true;
    }
    let Ok(wasm) = std::fs::read(&path) else {
        return false;
    };
    if let Some(dir) = compiled_dir()
        && shipped(&dir, &wasm, false).is_some()
    {
        return true;
    }
    cache_dir().is_some_and(|d| d.join(compiled_name(&wasm)).is_file())
}

/// libpandoc.wasm loaded for this process: compiled and its file written
/// if it was not (waiting for another process compiling it), else mapped.
pub(crate) fn prepare() -> Result<()> {
    instance_pre().map(|_| ())
}

/// The compiled file's name: the module's SHA-256 and the engine's
/// compatibility hash (another wasmtime, or other settings, another file).
fn compiled_name(wasm: &[u8]) -> String {
    use std::hash::{Hash, Hasher};
    let module = wasm_hash(wasm);
    let mut h = std::hash::DefaultHasher::new();
    engine().precompile_compatibility_hash().hash(&mut h);
    format!("{module}-{:016x}.cwasm", h.finish())
}

/// The module's SHA-256, in hexadecimal.
fn wasm_hash(wasm: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(wasm)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// This user's cache directory for libpandoc.wasm compiled, made if missing
/// (private to the user on Unix): `libpandoc/compiled` in
/// `$XDG_CACHE_HOME` (`~/.cache`), `~/Library/Caches` on macOS,
/// `%LOCALAPPDATA%` on Windows (`libpandoc` is libpandoc-python's too). None
/// if there is no such directory to be had.
fn cache_dir() -> Option<PathBuf> {
    let var = |k| {
        std::env::var_os(k)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = if cfg!(windows) {
        var("LOCALAPPDATA")
    } else if cfg!(target_os = "macos") {
        var("HOME").map(|h| h.join("Library/Caches"))
    } else {
        var("XDG_CACHE_HOME").or_else(|| var("HOME").map(|h| h.join(".cache")))
    }?;
    let dir = base.join("libpandoc").join("compiled");
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(&dir).ok()?;
    // a directory already there that others can write is not used: what is
    // mapped from it runs as this user
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&dir).ok()?.permissions().mode() & 0o022 != 0 {
            return None;
        }
    }
    Some(dir)
}

/// Write `bytes` to `file` whole or not at all: into a file of its own
/// first, renamed into place, so that a process mapping the file never sees
/// it change, and one that stops midway leaves no half of it.
fn write_whole(file: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = file.with_extension(format!("{}.tmp", std::process::id()));
    let r = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, file));
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

/// How long a compiled module unused stays in the cache (one each version of
/// libpandoc.wasm and wasmtime: 430 MB each).
const UNUSED: Duration = Duration::from_secs(14 * 24 * 3600);

/// `file` used now; the other files of its directory unused for
/// [`UNUSED`] removed (an older version's, a write that stopped midway).
fn prune(file: &Path) {
    let now = std::time::SystemTime::now();
    if let Ok(f) = std::fs::File::options().append(true).open(file) {
        let _ = f.set_modified(now);
    }
    let Some(dir) = file.parent() else { return };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|d| d > UNUSED));
        if p != file && old && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The module's instance: its WASI context, limits, and the way to the
/// filters on the calling thread.
pub(crate) struct Host {
    wasi: WasiP1Ctx,
    limits: Limits,
    hooks: mpsc::Sender<Request>,
    /// the call's token's flag, if it has one
    cancelled: Option<Arc<AtomicBool>>,
}

/// A filter's call: its index, the document and context, and where to
/// answer (status, bytes).
struct Request {
    index: u32,
    doc: Vec<u8>,
    context: Vec<u8>,
    answer: mpsc::Sender<(i32, Vec<u8>)>,
}

type Ctx<'a> = Caller<'a, Host>;

/// `libpandoc.filter(userdata, doc, doc_len, context, context_len, out)`:
/// the filter numbered `userdata`, run on the calling thread; its answer
/// is given with `pandoc_buffer_set`.
fn filter_import(
    mut c: Ctx,
    index: u32,
    doc: u32,
    doc_len: u32,
    ctx: u32,
    ctx_len: u32,
    out: u32,
) -> wasmtime::Result<i32> {
    let mem = c
        .get_export("memory")
        .and_then(|e| e.into_memory())
        .ok_or_else(|| wasmtime::Error::msg("libpandoc.wasm exports no memory"))?;
    let read = |c: &Ctx, p: u32, n: u32| -> wasmtime::Result<Vec<u8>> {
        let (p, n) = (p as usize, n as usize);
        mem.data(c)
            .get(p..p + n)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| wasmtime::Error::msg("a filter's arguments out of memory"))
    };
    let (doc, context) = (read(&c, doc, doc_len)?, read(&c, ctx, ctx_len)?);
    let (tx, rx) = mpsc::channel();
    let request = Request {
        index,
        doc,
        context,
        answer: tx,
    };
    let (status, answer) = match c.data().hooks.send(request) {
        Ok(()) => rx
            .recv()
            .unwrap_or((1, b"the filter's thread is gone".to_vec())),
        Err(_) => (1, b"no filters".to_vec()),
    };
    // cancelled while the filter ran: stopped now, not at the epoch's next
    // tick, which the module could outrun (a filter that saw the token
    // cancelled and returned, before `cancel` advanced the epoch)
    if c.data()
        .cancelled
        .as_ref()
        .is_some_and(|f| f.load(Ordering::SeqCst))
    {
        return Err(wasmtime::Error::new(Cancelled));
    }
    let p = func::<u32, u32>(&mut c, "malloc")?.call(&mut c, answer.len().max(1) as u32)?;
    if p == 0 {
        return Err(wasmtime::Error::msg("libpandoc.wasm is out of memory"));
    }
    mem.write(&mut c, p as usize, &answer)?;
    let set = func::<(u32, u32, u32), ()>(&mut c, "pandoc_buffer_set")?;
    set.call(&mut c, (out, p, answer.len() as u32))?;
    func::<u32, ()>(&mut c, "free")?.call(&mut c, p)?;
    Ok(status)
}

fn func<P: wasmtime::WasmParams, R: wasmtime::WasmResults>(
    c: &mut Ctx,
    name: &str,
) -> wasmtime::Result<wasmtime::TypedFunc<P, R>> {
    c.get_export(name)
        .and_then(|e| e.into_func())
        .ok_or_else(|| wasmtime::Error::msg(format!("libpandoc.wasm exports no {name}")))?
        .typed(&*c)
}

/// The `userdata` of pandadown's formats, which is no filter's index.
#[cfg(feature = "pandadown")]
const FORMAT: u32 = u32::MAX;

/// What to call: `pandoc_convert_filters` (options), `pandoc_convert_args`
/// (arguments), or `pandoc_main` (the command: its arguments, the program's
/// name first, and its filters as `filters_json`).
enum Call {
    Options(Vec<u8>),
    Args(Vec<CString>),
    Main(Vec<CString>, Option<Vec<u8>>),
}

/// Run the call in a fresh instance of the module, on a thread of its own
/// (the filters run on this one, where they live, given `options`); stopped
/// from outside when `cancel` (a token's flag) is set.
fn run<H: Hook>(
    m: &Mounts,
    dirs: &Dirs,
    call: Call,
    input: Option<&[u8]>,
    hooks: &mut [H],
    options: Option<&Value>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Raw> {
    let (timeout, max_memory) = dirs.limits()?;
    let pre = instance_pre()?;
    let nhooks = hooks.len();
    let (tx, rx) = mpsc::channel::<Request>();
    let mut caught = None;
    let started = Instant::now();
    let raw = std::thread::scope(|s| {
        let module = std::thread::Builder::new()
            .name("libpandoc-wasm".into())
            .stack_size(16 << 20)
            .spawn_scoped(s, || {
                let limits = (timeout, max_memory, cancel);
                instance(m, pre, tx, (call, nhooks), input, limits)
            })
            .map_err(|e| Error::new("PandocAppError", e.to_string()))?;
        for r in rx {
            #[cfg(feature = "pandadown")]
            if r.index == FORMAT {
                let _ = r.answer.send(crate::format_answer(&r.doc, &r.context));
                continue;
            }
            let result = match hooks.get_mut(r.index as usize) {
                Some(h) => panic::catch_unwind(AssertUnwindSafe(|| {
                    h.answer(&r.doc, &told(&r.context), options)
                })),
                None => Ok(Err("no such filter".into())),
            };
            let answer = match result {
                Ok(Ok(doc)) => (0, doc),
                Ok(Err(e)) => (1, e.to_string().into_bytes()),
                Err(p) => {
                    let msg = format!("the filter panicked: {}", crate::panic_message(&p));
                    caught.get_or_insert(p);
                    (1, msg.into_bytes())
                }
            };
            let _ = r.answer.send(answer);
        }
        module.join().unwrap_or_else(|p| panic::resume_unwind(p))
    });
    if let Some(p) = caught {
        panic::resume_unwind(p);
    }
    raw.map_err(|e| stopped(e, dirs, timeout, max_memory, started))?
}

/// Why the module stopped (a trap, or its runtime exited), as an error.
fn stopped(
    e: wasmtime::Error,
    dirs: &Dirs,
    timeout: Option<Duration>,
    max_memory: Option<usize>,
    started: Instant,
) -> Error {
    if e.downcast_ref::<Cancelled>().is_some() {
        return Error::new(Error::CANCELLED, "the call was cancelled");
    }
    if let (Some(t), Some(Trap::Interrupt)) = (timeout, e.downcast_ref()) {
        return Error::new(
            Error::TIMEOUT,
            format!(
                "the conversion was stopped after {:.1} s, its time limit ({}: {})",
                started.elapsed().as_secs_f64(),
                dirs.timeout_given(),
                t.as_secs_f64()
            ),
        );
    }
    let given = dirs.max_memory_given();
    let message = if let Some(m) = max_memory.filter(|_| e.downcast_ref::<OutOfMemory>().is_some())
    {
        format!("the conversion ran out of memory, its limit being {m} bytes ({given})")
    } else if let Some(I32Exit(n)) = e.downcast_ref() {
        let limit = max_memory.map_or("wasm's 4 GiB".into(), |m| format!("{m} bytes, {given}"));
        format!(
            "libpandoc.wasm stopped: its runtime exited with status {n}, most likely out of \
             memory (its limit: {limit})"
        )
    } else {
        format!("libpandoc.wasm stopped: {e:#}")
    };
    Error::new("Exception", message)
}

/// The call's cancel token was cancelled (the error the module stops with).
#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the call was cancelled")
    }
}

impl std::error::Error for Cancelled {}

/// The memory limit was reached (a marker in the error of the call).
#[derive(Debug)]
struct OutOfMemory;

impl std::fmt::Display for OutOfMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the memory limit was reached")
    }
}

impl std::error::Error for OutOfMemory {}

/// One instance of the module, seeing the mounts, running `call`, on this
/// process's standard input (unless `input` is given), output and error.
fn instance(
    m: &Mounts,
    pre: &InstancePre<Host>,
    hooks: mpsc::Sender<Request>,
    call: (Call, usize),
    input: Option<&[u8]>,
    (timeout, max_memory, cancel): (Option<Duration>, Option<usize>, Option<Arc<AtomicBool>>),
) -> wasmtime::Result<Result<Raw>> {
    let mut wasi = WasiCtxBuilder::new();
    wasi.arg("libpandoc")
        .inherit_stdout()
        .inherit_stderr()
        .allow_blocking_current_thread(true);
    for (k, v) in &m.env {
        wasi.env(k, v);
    }
    if input.is_none() {
        // pandoc reads standard input when it has no input file, as the
        // command does
        wasi.inherit_stdin();
    }
    wasi.preopened_dir(m.tmp.0.join("tmp"), TMP, FsPerms::ReadWrite)?;
    wasi.preopened_dir(m.tmp.0.join("nowhere"), NOWHERE, FsPerms::ReadOnly)?;
    for x in &m.mounts {
        let perms = match x.writable {
            true => FsPerms::ReadWrite,
            false => FsPerms::ReadOnly,
        };
        wasi.preopened_dir(&x.host, &x.guest, perms)?;
    }
    let host = Host {
        wasi: wasi.build_p1(),
        limits: Limits {
            max_memory,
            refused: false,
        },
        hooks,
        cancelled: cancel.clone(),
    };
    let mut store = Store::new(engine(), host);
    store.limiter(|h| &mut h.limits);
    if timeout.is_some() {
        ticking();
    }
    store.set_epoch_deadline(deadline(timeout));
    if let Some(cancelled) = cancel {
        // At every tick (and at once after a cancel: it advances the
        // epoch), whether to go on: the time limit, checked here too.
        let until = timeout.and_then(|t| Instant::now().checked_add(t));
        store.set_epoch_deadline(1);
        // Cancelled while the module loaded: the epoch that cancel advanced
        // came before this deadline, which nothing would then reach without
        // a time limit (the whole conversion ran). Cancelled from here on,
        // the epoch passes the deadline and the callback below decides.
        if cancelled.load(Ordering::SeqCst) {
            return Err(wasmtime::Error::new(Cancelled));
        }
        store.epoch_deadline_callback(move |_| {
            if cancelled.load(Ordering::SeqCst) {
                Err(wasmtime::Error::new(Cancelled))
            } else if until.is_some_and(|u| Instant::now() >= u) {
                Err(Trap::Interrupt.into())
            } else {
                Ok(UpdateDeadline::Continue(1))
            }
        });
    }
    let cwd = m.cwd_mounted.map_or(NOWHERE, |_| m.cwd.as_str());
    let r = call_in(&mut store, pre, call, input, cwd);
    match r {
        Err(e) if store.data().limits.refused => Err(e.context(OutOfMemory)),
        r => r,
    }
}

/// `call`, with this many filters of this process's.
fn call_in(
    store: &mut Store<Host>,
    pre: &InstancePre<Host>,
    (call, nhooks): (Call, usize),
    input: Option<&[u8]>,
    cwd: &str,
) -> wasmtime::Result<Result<Raw>> {
    let instance = pre.instantiate(&mut *store)?;
    let f = |store: &mut Store<Host>, name: &str| {
        instance
            .get_func(&mut *store, name)
            .ok_or_else(|| wasmtime::Error::msg(format!("libpandoc.wasm exports no {name}")))
    };
    f(store, "_initialize")?
        .typed::<(), ()>(&*store)?
        .call(&mut *store, ())?;
    let abi = f(store, "pandoc_abi_version")?
        .typed::<(), i32>(&*store)?
        .call(&mut *store, ())?;
    if let Err(e) = crate::compatible("libpandoc.wasm", abi) {
        return Ok(Err(e));
    }
    if f(store, "pandoc_init")?
        .typed::<(), i32>(&*store)?
        .call(&mut *store, ())?
        != 0
    {
        return Err(wasmtime::Error::msg("libpandoc.wasm: pandoc didn't start"));
    }
    let malloc = f(store, "malloc")?.typed::<u32, u32>(&*store)?;
    let mem = instance
        .get_memory(&mut *store, "memory")
        .ok_or_else(|| wasmtime::Error::msg("libpandoc.wasm exports no memory"))?;
    let put = |store: &mut Store<Host>, b: &[u8]| -> wasmtime::Result<u32> {
        let p = malloc.call(&mut *store, b.len().max(1) as u32)?;
        if p == 0 {
            return Err(wasmtime::Error::msg("libpandoc.wasm is out of memory"));
        }
        mem.write(&mut *store, p as usize, b)?;
        Ok(p)
    };
    #[cfg(feature = "pandadown")]
    {
        // pandadown's formats, the host's too (fn = NULL)
        let register = f(store, "pandoc_register_format")?;
        let register = register.typed::<(u32, u32, u32), i32>(&*store)?;
        for name in crate::engine::FORMATS {
            let p = put(store, &[name.as_bytes(), b"\0"].concat())?;
            if register.call(&mut *store, (p, 0, FORMAT))? != 0 {
                return Err(wasmtime::Error::msg(format!(
                    "libpandoc.wasm refused the format {name}"
                )));
            }
        }
    }
    let argv = |store: &mut Store<Host>, args: &[CString]| -> wasmtime::Result<u32> {
        let mut argv = Vec::new();
        for a in args {
            argv.extend_from_slice(&put(store, a.as_bytes_with_nul())?.to_le_bytes());
        }
        put(store, &argv)
    };
    // the module's callback filters are all the host's: pandoc_filter
    // {fn = NULL, userdata = i} (8 bytes on wasm32)
    let filters = |store: &mut Store<Host>| -> wasmtime::Result<u32> {
        let mut filters = Vec::new();
        for i in 0..nhooks as u32 {
            filters.extend_from_slice(&0u32.to_le_bytes());
            filters.extend_from_slice(&i.to_le_bytes());
        }
        put(store, &filters)
    };
    let p = put(store, &[cwd.as_bytes(), b"\0"].concat())?;
    f(store, "chdir")?
        .typed::<u32, i32>(&*store)?
        .call(&mut *store, p)?;
    let (ip, il) = match input {
        Some(b) => (put(store, b)?, b.len() as u32),
        None => (0, 0),
    };
    type Six = (u32, u32, u32, u32, u32, u32);
    let r = match call {
        Call::Options(o) => {
            let fp = filters(store)?;
            let op = put(store, &o)?;
            f(store, "pandoc_convert_filters")?
                .typed::<Six, u32>(&*store)?
                .call(&mut *store, (op, o.len() as u32, ip, il, fp, nhooks as u32))?
        }
        Call::Args(args) => {
            let ap = argv(store, &args)?;
            f(store, "pandoc_convert_args")?
                .typed::<(u32, u32, u32, u32), u32>(&*store)?
                .call(&mut *store, (args.len() as u32, ap, ip, il))?
        }
        Call::Main(args, filters_json) => {
            let ap = argv(store, &args)?;
            let (jp, jl, fp, fl) = match filters_json {
                Some(j) => (put(store, &j)?, j.len() as u32, filters(store)?, nhooks),
                None => (0, 0, 0, 0),
            };
            let status = f(store, "pandoc_main")?
                .typed::<Six, i32>(&*store)?
                .call(&mut *store, (args.len() as u32, ap, jp, jl, fp, fl as u32))?;
            return Ok(Ok(Raw {
                status,
                ..Raw::default()
            }));
        }
    };
    if r == 0 {
        return Err(wasmtime::Error::msg("libpandoc.wasm returned no result"));
    }
    // pandoc_result on wasm32: status, output, output_len, error_kind,
    // error_message, log; 4 bytes each
    let data = mem.data(&*store);
    let word = |i: usize| -> wasmtime::Result<u32> {
        let at = r as usize + 4 * i;
        let b = data
            .get(at..at + 4)
            .ok_or_else(|| wasmtime::Error::msg("libpandoc.wasm's result out of memory"))?;
        Ok(u32::from_le_bytes(b.try_into().expect("4 bytes")))
    };
    let cstring = |p: u32| -> Option<Vec<u8>> {
        let rest = data.get(p as usize..).filter(|_| p != 0)?;
        Some(rest[..rest.iter().position(|&b| b == 0)?].to_vec())
    };
    let text = |b: Option<Vec<u8>>| b.map(|b| String::from_utf8_lossy(&b).into_owned());
    let (out, out_len) = (word(1)? as usize, word(2)? as usize);
    Ok(Ok(Raw {
        status: word(0)? as i32,
        output: data.get(out..out + out_len).unwrap_or_default().to_vec(),
        kind: text(cstring(word(3)?)),
        message: text(cstring(word(4)?)),
        log: cstring(word(5)?).unwrap_or_else(|| b"[]".to_vec()),
    }))
}

// ---------------------------------------------------------------------------
// The entry points

/// A conversion's result, an error saying so when the working directory
/// isn't in the sandbox.
fn noted(mut raw: Raw, m: &Mounts) -> Raw {
    if raw.status != 0
        && let Some(note) = m.note()
    {
        raw.message = Some(format!("{}\n{note}", raw.message.unwrap_or_default()));
    }
    raw
}

/// The flag of the cancel token numbered `token`.
fn flag(token: &Value) -> Result<Arc<AtomicBool>> {
    let flag = token.as_i64().and_then(crate::cancel::flag);
    flag.ok_or_else(|| {
        refused(format!(
            "\"cancel-token\": {token} is no token (dropped, or not a CancelToken's)"
        ))
    })
}

/// A conversion's options (without the sandbox and the token) in the
/// sandbox, `hooks` the callbacks they name, told `user`.
pub(crate) fn convert_raw<H: Hook>(
    options: Vec<u8>,
    input: Option<&[u8]>,
    dirs: &Dirs,
    hooks: &mut [H],
    user: Option<&Value>,
    token: Option<&Value>,
) -> Result<Raw> {
    let cancel = token.map(flag).transpose()?;
    if cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(Error::new(Error::CANCELLED, "the call was cancelled"));
    }
    let m = Mounts::new(dirs)?;
    let raw = run(&m, dirs, Call::Options(options), input, hooks, user, cancel)?;
    Ok(noted(raw, &m))
}

/// `pandoc ARGS` in the sandbox: the arguments as they are.
pub(crate) fn args_raw(args: Vec<CString>, input: Option<&[u8]>, dirs: &Dirs) -> Result<Raw> {
    let m = Mounts::new(dirs)?;
    let none: &mut [Callback] = &mut [];
    let raw = run(&m, dirs, Call::Args(args), input, none, None, None)?;
    Ok(noted(raw, &m))
}

/// The module's pandoc command, `filters` (a JSON list naming `hooks`)
/// replacing those pandoc found.
pub(crate) fn main_raw<H: Hook>(
    args: Vec<CString>,
    filters: Option<Vec<u8>>,
    hooks: &mut [H],
    dirs: &Dirs,
) -> Result<i32> {
    let m = Mounts::new(dirs)?;
    let status = run(&m, dirs, Call::Main(args, filters), None, hooks, None, None)?.status;
    std::io::stdout()
        .flush()
        .map_err(|e| Error::new("PandocIOError", e.to_string()))?;
    if let Some(note) = m.note().filter(|_| status != 0) {
        eprintln!("{note}");
    }
    Ok(status)
}

/// [`crate::convert`] and [`crate::convert_with`] in the sandbox: the
/// options as they are, but for the sandbox; `filters` (if given) replace
/// the options' "filters", those of this process as callbacks.
pub(crate) fn convert(
    options: &Value,
    input: Option<&[u8]>,
    dirs: &Dirs,
    filters: Option<Callbacks<'_>>,
) -> Result<Output> {
    let mut o = options.clone();
    let Value::Object(map) = &mut o else {
        return Err(refused("options: an object"));
    };
    map.remove("sandbox");
    // The module takes no token: it is stopped from outside. The token is
    // the options' "cancel-token", or with untrusted options the one inside
    // "untrusted" (libpandoc 1.14's rule: a top-level one beside it is
    // refused, and left for the module to refuse).
    let token = match map.get("untrusted") {
        None | Some(Value::Bool(false)) => map.remove("cancel-token"),
        _ => match map.get_mut("untrusted") {
            Some(Value::Object(u)) => u.remove("cancel-token"),
            _ => None,
        },
    };
    let mut hooks = Vec::new();
    if let Some((entries, h)) = filters {
        map.insert("filters".into(), entries.into());
        hooks = h;
    }
    // what the callbacks are told: the options, the sandbox included
    let user = crate::user_options(options);
    let options = o.to_string().into_bytes();
    convert_raw(
        options,
        input,
        dirs,
        &mut hooks,
        Some(&user),
        token.as_ref(),
    )?
    .result()
}

/// [`crate::convert_args`] in the sandbox: the arguments as they are.
pub(crate) fn convert_args<S: AsRef<str>>(
    args: &[S],
    input: Option<&[u8]>,
    dirs: &Dirs,
) -> Result<Output> {
    args_raw(crate::c_strings(args)?, input, dirs)?.result()
}

/// [`crate::main`] in the sandbox: the module's pandoc command, on this
/// process's standard input, output and error; its exit status. `filters`
/// (if given) replace those pandoc found, those of this process as
/// callbacks.
pub(crate) fn main<S: AsRef<str>>(
    args: &[S],
    filters: Option<Callbacks<'_>>,
    dirs: &Dirs,
) -> Result<i32> {
    let (json, mut hooks) = match filters {
        Some((entries, hooks)) => (Some(Value::from(entries).to_string().into_bytes()), hooks),
        None => (None, Vec::new()),
    };
    main_raw(crate::c_strings(args)?, json, &mut hooks, dirs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_module_of_the_programs_installation() {
        let tmp = std::env::temp_dir().join(format!("libpandoc-beside-{}", std::process::id()));
        let put = |prefix: &Path| {
            let dir = prefix.join("share").join("libpandoc");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("libpandoc.wasm"), "").unwrap();
            dir.join("libpandoc.wasm")
        };
        let exe = tmp.join("env").join("Library").join("bin").join("p.exe");
        assert_eq!(module_beside(&exe, true), None);
        // a conda environment's on Windows: its prefix's share
        let environment = put(&tmp.join("env"));
        assert_eq!(module_beside(&exe, true), Some(environment));
        assert_eq!(module_beside(&exe, false), None);
        // the one beside `bin` comes first
        let beside = put(&tmp.join("env").join("Library"));
        assert_eq!(module_beside(&exe, true), Some(beside.clone()));
        assert_eq!(module_beside(&exe, false), Some(beside));
        // a program that is not in a `bin` has no installation
        let loose = tmp.join("env").join("Library").join("tools").join("p.exe");
        assert_eq!(module_beside(&loose, true), None);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn the_compiled_module_is_kept_and_mapped() {
        let Some(dir) = cache_dir() else {
            return; // no cache directory here: nothing kept, nothing to test
        };
        instance_pre().unwrap();
        let path = wasm_path().unwrap();
        let file = dir.join(compiled_name(&std::fs::read(&path).unwrap()));
        assert!(file.is_file(), "{} was not written", file.display());
        // loaded again: mapped from that file, the same module
        let m = module(&path).unwrap();
        assert!(m.get_export("pandoc_convert_filters").is_some());
        // and nothing of this process's left half written
        let mine = format!(".{}.tmp", std::process::id());
        let names = dir.read_dir().unwrap().flatten().map(|e| e.file_name());
        assert!(
            !names
                .into_iter()
                .any(|n| n.to_string_lossy().ends_with(&mine))
        );
    }

    /// A module compiled ahead, in a directory named to libpandoc: mapped
    /// when its name is the module's hash and wasmtime takes it; not when
    /// it is missing, damaged, or of another module.
    #[test]
    fn a_module_compiled_ahead_is_mapped_from_its_directory() {
        let t = TempDir::new().unwrap();
        // (module (func (export "f")))
        let wasm: &[u8] =
            b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x05\x01\x01f\0\0\x0a\x04\x01\x02\0\x0b";
        // (module (func (export "g")))
        let other: &[u8] =
            b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x05\x01\x01g\0\0\x0a\x04\x01\x02\0\x0b";
        assert!(shipped(&t.0, wasm, false).is_none(), "nothing there");
        let file = t.0.join(format!("{}.cwasm", wasm_hash(wasm)));
        std::fs::write(&file, engine().precompile_module(wasm).unwrap()).unwrap();
        let before = std::fs::metadata(&file).unwrap().modified().unwrap();
        let m = shipped(&t.0, wasm, false).expect("mapped");
        assert!(m.get_export("f").is_some());
        drop(m);
        // never written or marked used
        assert_eq!(
            std::fs::metadata(&file).unwrap().modified().unwrap(),
            before
        );
        // another module's file is not this one's
        assert!(shipped(&t.0, other, false).is_none());
        // damaged: refused, not an error
        std::fs::write(&file, b"not a compiled module").unwrap();
        assert!(shipped(&t.0, wasm, false).is_none());
    }

    #[test]
    fn a_damaged_file_is_made_again() {
        let Some(dir) = cache_dir() else { return };
        instance_pre().unwrap();
        // a module of its own, so that the real one is not touched
        let t = TempDir::new().unwrap();
        let wasm = t.0.join("tiny.wasm");
        // (module (func (export "f")))
        std::fs::write(
            &wasm,
            b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x05\x01\x01f\0\0\x0a\x04\x01\x02\0\x0b",
        )
        .unwrap();
        let file = dir.join(compiled_name(&std::fs::read(&wasm).unwrap()));
        std::fs::write(&file, b"not a compiled module").unwrap();
        let m = module(&wasm).unwrap();
        assert!(m.get_export("f").is_some());
        // unmapped before the file is removed below (Windows removes no
        // file that is mapped)
        drop(m);
        // written again whole: it loads
        // SAFETY: written just now by `module`, from `serialize`.
        let again = unsafe { Module::deserialize_file(engine(), &file) };
        let loaded = again.is_ok_and(|m| m.get_export("f").is_some());
        // (unmapped by now: Windows removes no file that is mapped)
        std::fs::remove_file(&file).unwrap();
        let _ = std::fs::remove_file(file.with_extension("lock"));
        assert!(loaded);
    }

    /// `(module (func (export "NAME")))`, NAME one letter: a module of a
    /// test's own, so that tests running at once use different files.
    fn tiny(name: u8) -> Vec<u8> {
        let mut m = b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x05\x01\x01f\0\0\x0a\x04\x01\x02\0\x0b".to_vec();
        let at = m.iter().position(|&b| b == b'f').unwrap();
        m[at] = name;
        m
    }

    #[test]
    fn compiled_the_same_as_wasmtime_compiles_it() {
        // on this crate's bounded pool, not through wasmtime's cache: the
        // same bytes as `Module::new` (wasmtime's own pool, its cache)
        // makes and serialises; libpandoc.wasm's file too, measured (the
        // same SHA-256 at 8 threads, at 32, and by `Module::new`)
        let wasm = tiny(b'g');
        let ours = compile(&wasm, Path::new("g.wasm")).unwrap();
        let theirs = Module::new(engine(), &wasm).unwrap().serialize().unwrap();
        assert_eq!(ours, theirs);
        let m = in_memory(ours).unwrap();
        assert!(m.get_export("g").is_some());
    }

    /// Compiled from a rayon worker whose pool has another conversion
    /// queued, one that waits on the module being loaded (as `instance_pre`
    /// waits, from an application converting pages in parallel): the worker
    /// waits for the compilation without running it, which would wait on
    /// the worker itself for ever (`para` building an untrusted site, its
    /// pages in parallel on 3 or 4 processors, hung so).
    #[test]
    fn compiled_from_a_worker_with_a_conversion_queued() {
        let (done, said) = mpsc::channel();
        std::thread::spawn(move || {
            let loaded = std::sync::OnceLock::new();
            let load = || {
                loaded
                    .get_or_init(|| compile(&tiny(b'w'), Path::new("w.wasm")).unwrap())
                    .len()
            };
            // one worker: the second job waits in its queue while the first
            // compiles
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap();
            let _ = done.send(pool.install(|| rayon::join(load, load)));
        });
        let (a, b) = said
            .recv_timeout(Duration::from_secs(120))
            .expect("the worker ran the queued conversion, which waits on it: deadlocked");
        assert_eq!(a, b);
    }

    #[test]
    fn one_process_compiles_the_others_wait() {
        let Some(dir) = cache_dir() else { return };
        let t = TempDir::new().unwrap();
        let wasm = t.0.join("tiny.wasm");
        std::fs::write(&wasm, tiny(b'h')).unwrap();
        let file = dir.join(compiled_name(&tiny(b'h')));
        let _ = std::fs::remove_file(&file);
        // another "process" compiling: its lock held (a lock of its own
        // file description, as another process's is)
        let held = lock(&file).unwrap();
        let waiter = {
            let wasm = wasm.clone();
            std::thread::spawn(move || module(&wasm).map(|m| m.get_export("h").is_some()))
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(!waiter.is_finished(), "it did not wait for the lock");
        write_whole(&file, &compile(&tiny(b'h'), &wasm).unwrap()).unwrap();
        #[cfg(unix)]
        let written = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&file).unwrap());
        drop(held);
        assert!(waiter.join().unwrap().unwrap());
        // mapped what the other wrote: not compiled and written again
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&file).unwrap()),
            written
        );
        // (unmapped by now: Windows removes no file that is mapped)
        std::fs::remove_file(&file).unwrap();
        let _ = std::fs::remove_file(file.with_extension("lock"));
    }

    #[test]
    fn unused_files_are_pruned() {
        let t = TempDir::new().unwrap();
        let at = |n: &str| t.0.join(n);
        let long_ago = std::time::SystemTime::now() - UNUSED - Duration::from_secs(60);
        for n in ["used.cwasm", "old.cwasm", "old.cwasm.1.tmp", "recent.cwasm"] {
            std::fs::write(at(n), b"x").unwrap();
        }
        for n in ["used.cwasm", "old.cwasm", "old.cwasm.1.tmp"] {
            let f = std::fs::File::options().append(true).open(at(n)).unwrap();
            f.set_modified(long_ago).unwrap();
        }
        prune(&at("used.cwasm"));
        assert!(at("used.cwasm").is_file());
        assert!(at("recent.cwasm").is_file());
        assert!(!at("old.cwasm").exists());
        assert!(!at("old.cwasm.1.tmp").exists());
        // used now: kept by the next prune
        let m = std::fs::metadata(at("used.cwasm"))
            .unwrap()
            .modified()
            .unwrap();
        assert!(m.elapsed().unwrap() < Duration::from_secs(60));
    }

    #[test]
    fn written_whole() {
        let t = TempDir::new().unwrap();
        let f = t.0.join("a.cwasm");
        write_whole(&f, b"one").unwrap();
        write_whole(&f, b"two").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"two");
        let names: Vec<_> =
            t.0.read_dir()
                .unwrap()
                .flatten()
                .map(|e| e.file_name())
                .collect();
        assert_eq!(names.len(), 3, "{names:?}"); // a.cwasm, tmp/ and nowhere/ (TempDir's)
    }
}
