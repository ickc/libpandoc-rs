//! Wasm filters (the example filters, built for wasm32-wasip1).
#![cfg(feature = "wasm")]

use std::path::PathBuf;
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libpandoc::convert_with;
use libpandoc::wasm::WasmFilter;
use serde_json::{Value, json};

mod common;
use common::quick;

/// The example filters' directory of .wasm files, built once.
fn filters() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        // a child of these tests takes its parent's: cargo puts the files in
        // place anew at each build, and the parent's other tests read them
        if let Some(built) = std::env::var_os("WASM_FILTERS_BUILT") {
            return built.into();
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../filters");
        let status = Command::new(env!("CARGO"))
            .args(["build", "--release", "--target", "wasm32-wasip1", "--quiet"])
            // (into `filters/target`, whatever this build's folder is)
            .env_remove("CARGO_TARGET_DIR")
            .current_dir(&root)
            .status()
            .expect("cargo");
        assert!(
            status.success(),
            "building the example filters (rustup target add wasm32-wasip1)"
        );
        root.join("target/wasm32-wasip1/release")
    })
}

fn wasm(name: &str) -> WasmFilter {
    WasmFilter::from_file(filters().join(format!("{name}.wasm"))).unwrap()
}

#[test]
fn a_wasm_filter_runs_in_the_conversion() {
    let out = convert_with(
        &json!({"from": "markdown", "to": "plain"}),
        Some(b"hello *world*"),
        vec![wasm("upper").into_filter()],
    )
    .unwrap();
    assert_eq!(out.text(), "HELLO WORLD\n");
}

#[test]
fn it_is_told_the_conversion() {
    let out = convert_with(
        &json!({"from": "commonmark_x", "to": "html5", "number-sections": true}),
        Some(b"x"),
        vec![wasm("conversion").into_filter()],
    )
    .unwrap();
    let text = out.text();
    let json_text = text
        .split("<code>")
        .nth(1)
        .unwrap()
        .split("</code>")
        .next()
        .unwrap();
    let told: Value = serde_json::from_str(&json_text.replace("&quot;", "\"")).unwrap();
    assert_eq!(told["number-sections"], true, "{told}");
    assert_eq!(told["format"], "html5");
    assert!(
        told["input-format"]
            .as_str()
            .unwrap()
            .starts_with("commonmark_x")
    );
    assert!(told["output-format"].as_str().unwrap().starts_with("html5"));
    assert_eq!(told["reader-options"], true);
    assert_eq!(told["pandoc-version"], libpandoc::pandoc_version().unwrap());
}

/// Its `PANDOC_SANDBOX`: whether pandoc's sandbox is on, and in the
/// directory sandbox (where it runs here, outside the module) true.
#[test]
fn it_is_told_whether_the_conversion_is_sandboxed() {
    let told = |options: Value| {
        let out =
            convert_with(&options, Some(b"x"), vec![wasm("conversion").into_filter()]).unwrap();
        let doc: Value = serde_json::from_slice(&out.bytes).unwrap();
        let blocks = doc["blocks"].as_array().unwrap();
        let told: Value =
            serde_json::from_str(blocks.last().unwrap()["c"][1].as_str().unwrap()).unwrap();
        told["sandbox"].clone()
    };
    assert_eq!(told(json!({"to": "json"})), "false");
    assert_eq!(told(json!({"to": "json", "sandbox": true})), "true");
    let dir = std::env::temp_dir();
    assert_eq!(
        told(json!({"to": "json", "sandbox": {"read": [dir], "timeout": 120}})),
        "true"
    );
}

/// An absolute path as a wasm filter names it: with `/`; on Windows
/// `C:\x` is `/c/x`.
fn named(p: &std::path::Path) -> String {
    let s = p.display().to_string().replace('\\', "/");
    let s = s.strip_prefix("//?/").unwrap_or(&s);
    match s.as_bytes() {
        [d, b':', ..] if cfg!(windows) => format!("/{}{}", d.to_ascii_lowercase() as char, &s[2..]),
        _ => s.to_owned(),
    }
}

#[test]
fn it_sees_only_what_it_is_given() {
    let base = std::env::temp_dir().join(format!("libpandoc-wasm-{}", std::process::id()));
    let (dir, other) = (base.join("given"), base.join("other"));
    for d in [&dir, &other] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(dir.join("part.txt"), "included").unwrap();
    std::fs::write(other.join("secret.txt"), "CANARY-WASM-API").unwrap();
    let include = |file: &str| format!("```include\n{file}\n```\n");
    let opts = json!({"from": "markdown", "to": "plain"});
    let run = |f: WasmFilter, file: &str| {
        convert_with(&opts, Some(include(file).as_bytes()), vec![f.into_filter()])
    };
    // the directory given, as the filter's current directory
    let f = wasm("include").preopen(&dir, ".", false);
    assert_eq!(run(f, "part.txt").unwrap().text().trim(), "included");
    // given as the variable gives it: by its absolute path, and its real
    // one (macOS's /var is /private/var; a Windows 8.3 name is long)
    let real = dir.canonicalize().unwrap();
    for part in [named(&dir.join("part.txt")), named(&real.join("part.txt"))] {
        let f = wasm("include").dirs([&dir]);
        assert_eq!(run(f, &part).unwrap().text().trim(), "included", "{part}");
    }
    // what is outside is missing
    let secret = named(&other.join("secret.txt"));
    let e = run(wasm("include").dirs([&dir]), &secret).unwrap_err();
    assert!(!e.message.contains("CANARY"), "{e}");
    assert!(e.message.ends_with("exited with status 3"), "{e}");
    // no directory: the file can't be read, the filter's failure fails the
    // conversion, and says it had none
    let e = run(wasm("include").no_files(), "part.txt").unwrap_err();
    assert_eq!(e.kind, "PandocFilterError");
    assert!(
        e.message
            .contains("exited with status 3 (it was given no directory)"),
        "{}",
        e.message
    );
    // a directory that doesn't exist, or isn't one: it fails before it runs
    for (d, says) in [
        (base.join("nope"), "does not exist"),
        (dir.join("part.txt"), "is not a directory"),
    ] {
        let e = run(wasm("include").dirs([&d]), "part.txt").unwrap_err();
        assert_eq!(e.kind, "PandocFilterError");
        let says = format!("include.wasm: {} {says}", d.display());
        assert!(e.message.contains(&says), "{}", e.message);
        assert!(!e.message.contains("LIBPANDOC_WASM_DIRS"), "{}", e.message);
    }
    std::fs::remove_dir_all(&base).unwrap();
}

/// With `LIBPANDOC_WASM_DIRS` set, a filter made without directories sees
/// its, and a program's own choice replaces it: `no_files()` is none, and
/// `dirs` its own. In a child process of this test program, given the
/// variable (tests share the process: none sets a variable).
#[test]
fn a_programs_choice_replaces_the_variable() {
    let base = std::env::temp_dir().join(format!("libpandoc-wasm-var-{}", std::process::id()));
    let (dir, other) = (base.join("given"), base.join("other"));
    for d in [&dir, &other] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(dir.join("part.txt"), "included").unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "with_the_variable",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("WASM_FILTERS_BUILT", filters())
        .env("LIBPANDOC_WASM_DIRS", &dir)
        .env("WASM_DIRS_CHILD", &other)
        .env("WASM_DIRS_FILE", named(&dir.join("part.txt")))
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_dir_all(&base).unwrap();
}

/// The child of [`a_programs_choice_replaces_the_variable`].
#[test]
fn with_the_variable() {
    let (Ok(other), Ok(file)) = (
        std::env::var("WASM_DIRS_CHILD"),
        std::env::var("WASM_DIRS_FILE"),
    ) else {
        return;
    };
    let input = format!("```include\n{file}\n```\n");
    let opts = json!({"from": "markdown", "to": "plain"});
    let run = |f: WasmFilter| convert_with(&opts, Some(input.as_bytes()), vec![f.into_filter()]);
    assert_eq!(run(wasm("include")).unwrap().text().trim(), "included");
    let e = run(wasm("include").no_files()).unwrap_err();
    assert!(
        e.message
            .ends_with("exited with status 3 (it was given no directory)"),
        "{e}"
    );
    let e = run(wasm("include").dirs([other])).unwrap_err();
    assert!(e.message.ends_with("exited with status 3"), "{e}");
}

#[test]
fn it_cannot_write_what_it_sees_unless_told() {
    let dir = std::env::temp_dir().join(format!("libpandoc-wasm-w-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = b"```write\nout.txt\n```\n";
    let opts = json!({"from": "markdown", "to": "plain"});
    let f = wasm("misbehave").no_files().preopen(&dir, ".", false);
    let e = convert_with(&opts, Some(input), vec![f.into_filter()]).unwrap_err();
    assert!(e.message.contains("exited with status 3"), "{}", e.message);
    assert!(!dir.join("out.txt").exists());
    let f = wasm("misbehave").no_files().preopen(&dir, ".", true);
    convert_with(&opts, Some(input), vec![f.into_filter()]).unwrap();
    assert!(dir.join("out.txt").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// What a filter's own limits don't cover: it returns the document, and
/// pandoc writes that with the process's access. A filter given no directory
/// names a file it can't open itself, and a writer that embeds files reads
/// it. In pandoc's sandbox the file isn't read.
#[test]
fn what_it_returns_is_written_with_pandocs_access() {
    let dir = std::env::temp_dir().join(format!("libpandoc-wasm-e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let canary = dir.join("canary.txt");
    std::fs::write(&canary, "CANARY-wasm-embed").unwrap();
    let input = format!(
        "```embed\n{}\n```\n",
        canary.display().to_string().replace('\\', "/")
    );
    let opts = json!({"from": "markdown", "to": "html", "standalone": true,
                      "embed-resources": true, "metadata": {"title": "t"}});
    let f = wasm("misbehave").no_files();
    let out = convert_with(&opts, Some(input.as_bytes()), vec![f.into_filter()]).unwrap();
    assert!(out.text().contains("CANARY-wasm-embed"), "{}", out.text());
    let mut sandboxed = opts.clone();
    sandboxed["sandbox"] = true.into();
    let f = wasm("misbehave").no_files();
    let out = convert_with(&sandboxed, Some(input.as_bytes()), vec![f.into_filter()]).unwrap();
    assert!(!out.text().contains("CANARY-wasm-embed"), "{}", out.text());
    assert!(out.text().contains("canary.txt"), "{}", out.text());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_filter_is_stopped_at_its_time_limit() {
    let f = wasm("misbehave").timeout(Some(Duration::from_millis(300)));
    let started = Instant::now();
    let e = convert_with(
        &json!({"from": "markdown", "to": "plain"}),
        Some(b"```spin\n```\n"),
        vec![f.into_filter()],
    )
    .unwrap_err();
    assert_eq!(e.kind, "PandocFilterError");
    assert!(e.message.contains("its time limit"), "{}", e.message);
    assert!(quick(started.elapsed(), Duration::from_secs(10)));
    // and one that finishes in time is unaffected
    let f = wasm("upper").timeout(Some(Duration::from_secs(60)));
    let out = convert_with(
        &json!({"from": "markdown", "to": "plain"}),
        Some(b"hi"),
        vec![f.into_filter()],
    );
    assert_eq!(out.unwrap().text(), "HI\n");
}

/// A filter's time includes its calls to pandoc: each runs with what the
/// filter has left as its "timeout", so one call on a slow document (the
/// study's 100,000 nested block quotes, over 15 s natively) can't outlast
/// it.
#[test]
fn a_filters_time_limit_covers_its_calls_to_pandoc() {
    let slow = ">".repeat(100_000);
    let requests = [
        json!({"convert": [{"from": "markdown", "to": "html"}, slow]}),
        json!({"read_many": [[slow], {"from": "markdown"}]}),
        // and the filter's own shorter "timeout" is kept
        json!({"convert": [{"from": "markdown", "to": "html", "timeout": 0.2}, slow]}),
    ];
    for (i, request) in requests.iter().enumerate() {
        let input = format!("```call\n{request}\n```\n");
        let f = wasm("calls").timeout(Some(Duration::from_secs(1)));
        let started = Instant::now();
        let r = convert_with(
            &json!({"from": "markdown", "to": "json"}),
            Some(input.as_bytes()),
            vec![f.into_filter()],
        );
        let took = started.elapsed();
        eprintln!("request {i}: {took:?}");
        if i < 2 {
            let e = r.unwrap_err();
            assert_eq!(e.kind, "PandocFilterError");
            assert!(e.message.contains("its time limit"), "{}", e.message);
            assert!(quick(took, Duration::from_secs(4)), "{i}: {took:?}");
        } else {
            let doc: Value = serde_json::from_slice(&r.unwrap().bytes).unwrap();
            let answer = doc["blocks"][0]["c"][1].as_str().unwrap();
            assert!(answer.contains("\"Timeout\""), "{answer}");
        }
    }
}

#[test]
fn a_filter_is_stopped_at_its_memory_limit() {
    let f = wasm("misbehave").max_memory(Some(64 << 20));
    let e = convert_with(
        &json!({"from": "markdown", "to": "plain"}),
        Some(b"```hog\n```\n"),
        vec![f.into_filter()],
    )
    .unwrap_err();
    assert_eq!(e.kind, "PandocFilterError");
    assert!(e.message.contains("out of memory"), "{}", e.message);
    assert!(e.message.contains("67108864 bytes"), "{}", e.message);
}

#[test]
fn limits_are_read_as_pandoc_writes_them() {
    use libpandoc::wasm::{parse_memory, parse_timeout};
    assert_eq!(parse_timeout("2"), Ok(Some(Duration::from_secs(2))));
    assert_eq!(parse_timeout("0.5"), Ok(Some(Duration::from_millis(500))));
    assert_eq!(parse_timeout(""), Ok(None));
    assert_eq!(parse_timeout("0"), Ok(None));
    assert!(parse_timeout("-1").is_err());
    assert!(parse_timeout("2s").is_err());
    assert_eq!(parse_memory("512M"), Ok(Some(512 << 20)));
    assert_eq!(parse_memory("1g"), Ok(Some(1 << 30)));
    assert_eq!(parse_memory("4096"), Ok(Some(4096)));
    assert_eq!(parse_memory("64k"), Ok(Some(64 << 10)));
    assert_eq!(parse_memory(""), Ok(None));
    assert!(parse_memory("12x").is_err());
    assert!(parse_memory("M").is_err());
}

#[test]
fn not_a_wasm_file() {
    assert!(WasmFilter::from_bytes("x", b"not wasm").is_err());
}

#[test]
fn a_filter_calls_pandoc_as_the_document_is_read() {
    let input = b"```parse\n*a*\n```\n\n```parse\n# b\n```\n";
    let out = convert_with(
        &json!({"from": "markdown", "to": "html"}),
        Some(input),
        vec![wasm("parse").into_filter()],
    )
    .unwrap();
    assert_eq!(out.text(), "<p><em>a</em></p>\n<h1 id=\"b\">b</h1>\n");
}

/// The `calls` filter's answers to requests (see filters/src/bin/calls.rs).
fn calls(requests: &[Value]) -> Vec<Value> {
    let input: String = requests
        .iter()
        .map(|r| format!("```call\n{r}\n```\n\n"))
        .collect();
    let out = convert_with(
        &json!({"from": "markdown", "to": "json"}),
        Some(input.as_bytes()),
        vec![wasm("calls").into_filter()],
    )
    .unwrap();
    let doc: Value = serde_json::from_slice(&out.bytes).unwrap();
    doc["blocks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| serde_json::from_str(b["c"][1].as_str().unwrap()).unwrap())
        .collect()
}

#[test]
fn a_filter_calls_convert_read_many_and_query() {
    let a = calls(&[
        json!({"convert": [{"from": "markdown", "to": "html"}, "*x*"]}),
        json!({"read_many": [["a", "*b*"], {"from": "markdown"}]}),
        json!({"query": ["version", null]}),
    ]);
    assert_eq!(a[0], json!({"ok": "<p><em>x</em></p>\n"}));
    assert_eq!(a[1]["ok"].as_array().unwrap().len(), 2);
    assert_eq!(a[1]["ok"][1]["blocks"][0]["c"][0]["t"], "Emph");
    assert_eq!(a[2], json!({"ok": libpandoc::pandoc_version().unwrap()}));
}

#[test]
fn a_filters_calls_get_no_files_programs_or_lua() {
    let a = calls(&[
        json!({"convert": [{"from": "markdown", "to": "html", "filters": ["/bin/sh"]}, "x"]}),
        json!({"convert": [{"from": "markdown", "to": "html", "output-file": "out.html"}, "x"]}),
        json!({"convert": [{"from": "markdown", "to": "writer.lua"}, "x"]}),
        json!({"convert": [{"from": "markdown", "to": "pdf"}, "x"]}),
        json!({"convert": [{"from": "markdown", "to": "html"}, null]}),
        json!({"read_many": [["x"], {"from": "markdown", "data-dir": "/"}]}),
        json!({"query": ["parse-args", {"args": ["-d", "x.yaml"]}]}),
    ]);
    for x in &a {
        assert_eq!(x["error"][0], "PandocOptionError", "{x}");
    }
    assert!(
        a[0]["error"][1]
            .as_str()
            .unwrap()
            .contains("not allowed for untrusted code: filters")
    );
}

/// A filter can't name a cancel token: the host writes `"untrusted"` over
/// what it wrote (its calls stop with the conversion they run in), and a
/// top-level `"cancel-token"` is refused.
#[test]
fn a_filter_names_no_cancel_token() {
    let t = libpandoc::CancelToken::new().unwrap();
    t.cancel();
    let a = calls(&[
        json!({"convert": [{"to": "html", "untrusted": {"cancel-token": t.id()}}, "*x*"]}),
        json!({"convert": [{"to": "html", "cancel-token": t.id()}, "*x*"]}),
        json!({"read_many": [["x"], {"untrusted": {"cancel-token": t.id()}}]}),
    ]);
    assert_eq!(a[0], json!({"ok": "<p><em>x</em></p>\n"}));
    assert_eq!(a[1]["error"][0], "PandocOptionError", "{}", a[1]);
    assert_eq!(a[2]["ok"].as_array().unwrap().len(), 1, "{}", a[2]);
}

#[test]
fn a_filters_calls_are_sandboxed() {
    // LaTeX's \input reads a file: not in pandoc's sandbox
    let dir = std::env::temp_dir().join(format!("libpandoc-sandbox-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let secret = dir.join("secret.tex");
    std::fs::write(&secret, "SECRET").unwrap();
    let tex = format!("\\input{{{}}}", secret.display());
    let a = calls(&[
        json!({"read_many": [[tex], {"from": "latex"}]}),
        json!({"convert": [{"from": "latex", "to": "plain"}, tex]}),
    ]);
    assert!(!a[0].to_string().contains("SECRET"), "{}", a[0]);
    assert!(!a[1].to_string().contains("SECRET"), "{}", a[1]);
    // natively, not sandboxed, it is read
    let doc = libpandoc::read(&tex, "latex").unwrap();
    assert!(panir::to_string(&doc).contains("SECRET"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Consecutive wasm filters are one exchange with pandoc, as any filters of
/// this process: two give what they give apart, and so does a run of
/// filters in Rust, wasm and on JSON, in the order given.
#[test]
fn wasm_filters_run_together() {
    let options =
        |separate: bool| json!({"from": "markdown", "to": "plain", "separate-filters": separate});
    let input = b"# A head\n\nhello [link](x.md) `code`{.c}\n";
    let both = |separate| {
        convert_with(
            &options(separate),
            Some(input),
            vec![wasm("upper").into_filter(), wasm("modify").into_filter()],
        )
        .unwrap()
        .text()
        .into_owned()
    };
    assert_eq!(both(false), both(true));
    assert!(both(false).contains("HELLO"), "{}", both(false));
    let mixed = |separate| {
        let push = |s: &'static str| {
            libpandoc::Filter::func(move |doc, _| {
                doc.blocks.push(panir::Block::Para(panir::inlines(s)));
                Ok(())
            })
        };
        let filters = vec![
            push("b"),
            wasm("upper").into_filter(),
            push("c1"),
            libpandoc::Filter::raw(|doc, _| {
                Ok(String::from_utf8_lossy(doc)
                    .replace("\"c1\"", "\"c2\"")
                    .into_bytes())
            }),
            wasm("identity").into_filter(),
            push("d"),
        ];
        convert_with(&options(separate), Some(b"a"), filters)
            .unwrap()
            .text()
            .into_owned()
    };
    assert_eq!(mixed(false), "A\n\nB\n\nc2\n\nd\n");
    assert_eq!(mixed(false), mixed(true));
}

/// What a wasm filter writes the next filter of the run gets as it is,
/// unchecked: one that can't read it fails, and says whose it was;
/// apart, pandoc refuses it after the first. (`identity` doesn't read it:
/// pandoc then refuses it at the end of the run.)
#[test]
fn a_wasm_filter_hands_on_its_bytes_unchecked() {
    let run = |second: &str, separate: bool| {
        convert_with(
            &json!({"from": "markdown", "to": "plain", "separate-filters": separate}),
            Some(b"```garble\n```\n"),
            vec![wasm("misbehave").into_filter(), wasm(second).into_filter()],
        )
        .unwrap_err()
    };
    let e = run("upper", false);
    assert!(
        e.message.contains("filters[1]: ")
            && e.message.contains("upper.wasm exited")
            && e.message.contains(
                "(its input is what filters[0] wrote, unchecked: \
                 LIBPANDOC_SEPARATE_FILTERS=1 has pandoc check it)"
            ),
        "{e}"
    );
    for (second, separate) in [("upper", true), ("identity", false)] {
        let e = run(second, separate);
        assert_eq!(e.kind, "PandocFilterError");
        assert!(e.message.contains("invalid document"), "{e}");
        assert!(!e.message.contains("its input is what"), "{e}");
    }
}

#[test]
fn what_it_writes_is_capped_as_its_memory() {
    for (class, stream) in [("flood", "output"), ("flood-error", "error")] {
        let got = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = got.clone();
        let f = wasm("misbehave")
            .max_memory(Some(16 << 20))
            .stderr_to(move |b| {
                count.fetch_add(b.len(), std::sync::atomic::Ordering::SeqCst);
            });
        let e = convert_with(
            &json!({"from": "markdown", "to": "plain"}),
            Some(format!("```{class}\n```\n").as_bytes()),
            vec![f.into_filter()],
        )
        .unwrap_err();
        let said = format!("to its standard {stream}");
        assert!(e.message.contains(&said), "{e}");
        let got = got.load(std::sync::atomic::Ordering::SeqCst);
        assert!(got <= 16 << 20, "{got}");
        assert_eq!(got > 0, class == "flood-error");
    }
}
