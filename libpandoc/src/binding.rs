//! libpandoc on bytes, for our own bindings in other languages
//! (libpandoc-python): options, contexts and results as the JSON text they
//! are, a callback's error the caller's to keep. Hidden, and no part of this
//! crate's promise: it changes with what those bindings need.

use std::ffi::{CStr, c_char, c_int};

use libpandoc_sys as sys;
use serde_json::Value;

use crate::{BoxError, Raw, Result, loaded, ptr, take_raw, with_hooks};

/// A call's result: libpandoc's, whether it failed or not (`status`), the
/// log as its JSON.
pub struct Answer {
    pub status: i32,
    pub output: Vec<u8>,
    pub kind: Option<String>,
    pub message: Option<String>,
    pub log: Vec<u8>,
}

impl From<Raw> for Answer {
    fn from(r: Raw) -> Self {
        Answer {
            status: r.status,
            output: r.output,
            kind: r.kind,
            message: r.message,
            log: r.log,
        }
    }
}

/// A callback's function: the document and the context, the new document.
pub type HookFn<'a> = Box<dyn FnMut(&[u8], &[u8]) -> Result<Vec<u8>, BoxError> + 'a>;

/// A callback, called on the thread that called pandoc.
pub struct Hook<'a>(pub HookFn<'a>);

impl crate::Hook for Hook<'_> {
    fn answer(
        &mut self,
        doc: &[u8],
        context: &[u8],
        _: Option<&Value>,
    ) -> Result<Vec<u8>, BoxError> {
        (self.0)(doc, context)
    }
}

/// The oldest libpandoc this crate works with (`LIBPANDOC_ABI_VERSION`).
pub const MIN_ABI_VERSION: i32 = crate::ABI;

/// The version of the libpandoc loaded.
pub fn abi_version() -> i32 {
    sys::pandoc_abi_version()
}

/// Whether the libpandoc loaded is one this crate works with; pandadown's
/// formats registered with it. (Every call here does it first.)
pub fn load() -> Result<()> {
    loaded()
}

/// Convert: `options` name `hooks[i]` as `{"type": "callback", "index": i}`.
pub fn convert(options: &[u8], input: Option<&[u8]>, hooks: &mut [Hook<'_>]) -> Result<Answer> {
    loaded()?;
    let (ip, il) = ptr(input);
    Ok(with_hooks(hooks, None, |array| {
        // SAFETY: `options` and `input` (or NULL) are given with their
        // lengths and borrowed for the call; `array` is `with_hooks`'s,
        // valid until it returns; `take_raw` gets the result fresh.
        unsafe {
            take_raw(sys::pandoc_convert_filters(
                options.as_ptr().cast(),
                options.len(),
                ip,
                il,
                array.as_ptr(),
                array.len(),
            ))
        }
    })
    .into())
}

fn argv(args: &[&CStr]) -> (c_int, Vec<*const c_char>) {
    let ptrs: Vec<_> = args.iter().map(|a| a.as_ptr()).collect();
    (ptrs.len() as c_int, ptrs)
}

/// Convert, as `pandoc ARGS`: the arguments name `hooks[i]` as
/// `--lua-filter=libpandoc:callback/i`.
pub fn convert_args(
    args: &[&CStr],
    input: Option<&[u8]>,
    hooks: &mut [Hook<'_>],
) -> Result<Answer> {
    loaded()?;
    let (n, ptrs) = argv(args);
    let (ip, il) = ptr(input);
    Ok(with_hooks(hooks, None, |array| {
        // SAFETY: `ptrs` holds `n` pointers to NUL-terminated strings, which
        // `args` borrows past the call; the rest as in `convert`.
        unsafe {
            take_raw(sys::pandoc_convert_args_filters(
                n,
                ptrs.as_ptr(),
                ip,
                il,
                array.as_ptr(),
                array.len(),
            ))
        }
    })
    .into())
}

/// The pandoc command (`args[0]`: the program's name): its exit status.
/// `filters`, a JSON list naming `hooks`, replaces those pandoc found.
pub fn main(args: &[&CStr], filters: Option<&[u8]>, hooks: &mut [Hook<'_>]) -> Result<i32> {
    loaded()?;
    let (n, ptrs) = argv(args);
    let (fp, fl) = ptr(filters);
    Ok(with_hooks(hooks, None, |array| {
        // SAFETY: as in `convert_args`, `filters` (or NULL) with its length.
        unsafe { sys::pandoc_main(n, ptrs.as_ptr(), fp, fl, array.as_ptr(), array.len()) }
    }))
}

/// `pandoc_read_many`.
pub fn read_many(request: &[u8]) -> Result<Answer> {
    loaded()?;
    // SAFETY: `request` is given with its length and borrowed for the call;
    // `take_raw` gets the result fresh.
    Ok(unsafe {
        take_raw(sys::pandoc_read_many(
            request.as_ptr().cast(),
            request.len(),
        ))
    }
    .into())
}

/// `pandoc_query`.
pub fn query(query: &[u8]) -> Result<Answer> {
    loaded()?;
    // SAFETY: as `read_many`.
    Ok(unsafe { take_raw(sys::pandoc_query(query.as_ptr().cast(), query.len())) }.into())
}

/// `pandoc_set_num_threads`.
pub fn set_num_threads(n: c_int) -> c_int {
    sys::pandoc_set_num_threads(n)
}

/// Run a wasm filter on a document, given libpandoc's context for a callback.
#[cfg(feature = "wasm")]
pub fn run_wasm(
    f: &crate::wasm::WasmFilter,
    doc: &[u8],
    context: &[u8],
) -> Result<Vec<u8>, BoxError> {
    f.run(doc, &crate::conversion(context, None))
}

/// A directory sandbox, for the calls above run in libpandoc.wasm.
#[cfg(feature = "wasm")]
pub mod sandboxed {
    use std::ffi::CStr;
    use std::path::PathBuf;

    use super::{Answer, Hook};
    use crate::{Raw, Result, sandbox, wasm};

    /// The directories, and the limits: `None`: the environment's; 0: none.
    #[derive(Default)]
    pub struct Dirs {
        pub read: Vec<PathBuf>,
        pub write: Vec<PathBuf>,
        pub timeout: Option<f64>,
        pub max_memory: Option<u64>,
    }

    impl From<Dirs> for sandbox::Dirs {
        fn from(d: Dirs) -> Self {
            sandbox::Dirs {
                read: d.read,
                write: d.write,
                timeout: d.timeout.map(limit_time),
                max_memory: d.max_memory.map(limit_memory),
            }
        }
    }

    /// Seconds as a limit (0: none).
    pub fn limit_time(t: f64) -> Option<std::time::Duration> {
        wasm::seconds(t).filter(|_| t > 0.0)
    }

    /// Bytes as a limit (0: none; more than a `usize` holds: none in practice).
    pub fn limit_memory(n: u64) -> Option<usize> {
        (n > 0).then(|| usize::try_from(n).unwrap_or(usize::MAX))
    }

    /// The libpandoc.wasm to use when `LIBPANDOC_WASM` names none.
    pub fn give_wasm(path: PathBuf) {
        sandbox::give_wasm(path);
    }

    /// A failure of the sandbox's own as a call's answer.
    fn answer(r: Result<Raw>) -> Answer {
        r.unwrap_or_else(|e| Raw {
            status: 1,
            kind: Some(e.kind),
            message: Some(e.message),
            log: b"[]".to_vec(),
            ..Raw::default()
        })
        .into()
    }

    /// [`super::convert`] in the sandbox; `token`: a [`crate::CancelToken`]'s
    /// number, never in the options.
    pub fn convert(
        dirs: Dirs,
        options: &[u8],
        input: Option<&[u8]>,
        hooks: &mut [Hook<'_>],
        token: Option<i64>,
    ) -> Answer {
        let token = token.map(Into::into);
        answer(sandbox::convert_raw(
            options.to_vec(),
            input,
            &dirs.into(),
            hooks,
            None,
            token.as_ref(),
        ))
    }

    /// [`super::convert_args`] in the sandbox.
    pub fn convert_args(dirs: Dirs, args: &[&CStr], input: Option<&[u8]>) -> Answer {
        let args = args.iter().map(|&a| a.to_owned()).collect();
        answer(sandbox::args_raw(args, input, &dirs.into()))
    }

    /// [`super::main`] in the sandbox; an error is the sandbox's own.
    pub fn main(
        dirs: Dirs,
        args: &[&CStr],
        filters: Option<&[u8]>,
        hooks: &mut [Hook<'_>],
    ) -> Result<i32> {
        let args = args.iter().map(|&a| a.to_owned()).collect();
        sandbox::main_raw(args, filters.map(<[u8]>::to_vec), hooks, &dirs.into())
    }
}
