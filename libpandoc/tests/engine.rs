//! pandadown's formats inside pandoc's runs: what pandadown itself makes of
//! the same text, wherever a format is taken.
#![cfg(feature = "pandadown")]

use libpandoc::{Filter, convert, convert_args, convert_with, read, read_many, write, write_with};
use pandadown::{Extensions, Options, Wrap, WriteOptions};
use serde_json::json;

const TEXT: &str = "---\ntitle: A *title*\nn: 1\n---\n\n# One {#one .c}\n\n\
    A [span]{.x} with a note[^a], $x^2$, \"quotes\" and @key [see @b, p. 3].\n\n\
    [^a]: The note.\n\n::: {.box k=\"v\"}\n- [ ] a\n- b\n\n  c\n:::\n\n\
    | a | b |\n|---|--:|\n| 1 | 2 |\n\n```{.rust .y}\nfn main() {}\n```\n\n\
    <div>raw</div>\n\n中文 and a\\\nbreak\n";

fn direct(format: &str) -> panir::Pandoc {
    pandadown::parse_with(
        TEXT,
        &Options::new(Extensions::from_format(format).unwrap()),
    )
}

#[test]
fn reads_as_pandadown_does() {
    for (name, format) in [
        ("pfm", "pfm"),
        ("pandadown:pfm-smart", "pfm-smart"),
        ("pandadown:commonmark", "commonmark"),
        (
            "pandadown:commonmark_x+hard_line_breaks",
            "commonmark_x+hard_line_breaks",
        ),
        ("pandadown:gfm", "gfm"),
    ] {
        assert_eq!(read(TEXT, name).unwrap(), direct(format), "{name}");
        let many = read_many(&[TEXT, TEXT], &json!({ "from": name })).unwrap();
        // (a fragment's metadata too: the text has a block)
        for doc in many.all().unwrap() {
            assert_eq!(doc, direct(format), "{name}, many");
        }
    }
}

#[test]
fn writes_as_pandadown_does() {
    let doc = direct("pfm");
    let mut fragment = doc.clone();
    fragment.meta.clear();
    for (wrap, name) in [
        (Wrap::Auto, "auto"),
        (Wrap::None, "none"),
        (Wrap::Preserve, "preserve"),
    ] {
        for to in ["pfm", "pfm-smart", "commonmark_x", "gfm", "commonmark"] {
            let e = Extensions::from_format(to).unwrap();
            let o = WriteOptions { wrap, columns: 40 };
            let format = match to.starts_with("pfm") {
                true => to.to_owned(),
                false => format!("pandadown:{to}"),
            };
            let options = json!({"to": format, "wrap": name, "columns": 40});
            let out = write_with(&doc, &options).unwrap();
            assert_eq!(
                out.text(),
                pandadown::to_markdown_with(&fragment, e, &o),
                "{to}, {name}"
            );
            let mut options = options;
            options["standalone"] = true.into();
            let out = write_with(&doc, &options).unwrap();
            assert_eq!(
                out.text(),
                pandadown::to_markdown_with(&doc, e, &o),
                "{to}, {name}, whole"
            );
        }
    }
}

/// Without the prefix, pandoc's own.
#[test]
fn the_name_says_the_engine() {
    // (pandoc has no pfm)
    assert!(read("a", "pandoc:pfm").is_err());
    let text = "*a*";
    for f in [
        "commonmark_x",
        "pandoc:commonmark_x",
        "pandadown:commonmark_x",
    ] {
        assert_eq!(
            write(&read(text, f).unwrap(), "pandoc:html")
                .unwrap()
                .text(),
            "<p><em>a</em></p>\n"
        );
    }
    let e = read(text, "pfm+nonsense").unwrap_err();
    assert_eq!(e.kind, "PandocFormatError");
    assert!(
        e.message.contains("unknown extension \"nonsense\""),
        "{}",
        e.message
    );
    let e = convert(&json!({"from": "pfm", "to": "pfm-grid_tables"}), Some(b"a")).unwrap_err();
    assert!(
        e.message.contains("pfm is not written without grid_tables"),
        "{}",
        e.message
    );
}

#[test]
fn inside_pandocs_runs() {
    // filters are told the format, and read fragments with it
    let filter = Filter::func(|doc, c| {
        assert_eq!(c.input_format.as_deref(), Some("pfm+mark"));
        let more = libpandoc::read_as("==marked==", c)?;
        doc.blocks.extend(more.blocks);
        Ok(())
    });
    let out = convert_with(
        &json!({"from": "pfm+mark", "to": "html"}),
        Some(b"a"),
        vec![filter],
    )
    .unwrap();
    assert!(out.text().contains("<mark>marked</mark>"), "{}", out.text());

    // citations rendered are text to the writer, and else citations
    let refs = "---\nreferences:\n- id: k\n  type: book\n  title: T\n  author: [{family: F}]\n  issued: 2001\n---\n\n[@k]\n";
    let to = |citeproc: bool| {
        let options = json!({"from": "pfm", "to": "pfm", "citeproc": citeproc});
        convert(&options, Some(refs.as_bytes()))
            .unwrap()
            .text()
            .into_owned()
    };
    assert_eq!(to(false), "[@k]\n");
    assert!(to(true).starts_with("(F 2001)\n"), "{}", to(true));

    // the command's arguments, and a file's links rebased on its directory
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("engine");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/a.md"), "![](i.png)\n").unwrap();
    let file = dir.join("sub/a.md").to_str().unwrap().to_owned();
    let out = convert_args(
        &["-f", "pfm+rebase_relative_paths", "-t", "pfm", &file],
        None,
    )
    .unwrap();
    assert!(out.text().contains("sub/i.png"), "{}", out.text());

    // an included file, by its own format
    std::fs::write(dir.join("part.md"), "[x]{.y} ==z==\n").unwrap();
    let part = dir.join("part.md").to_str().unwrap().replace('\\', "/");
    let doc = format!("::: {{include=\"{part}\" format=\"pfm+mark\"}}\n:::\n");
    let out = convert_with(
        &json!({"from": "markdown", "to": "html"}),
        Some(doc.as_bytes()),
        vec![Filter::panclude_roots([dir.to_str().unwrap()])],
    )
    .unwrap();
    assert!(
        out.text().contains("<mark>z</mark>"),
        "{} {:?}",
        out.text(),
        out.log
    );

    // for untrusted options too: it reads nothing
    let options = libpandoc::untrusted(json!({"from": "pfm", "to": "pandadown:gfm"}), None);
    assert_eq!(
        convert(&options.unwrap(), Some(b"~~a~~")).unwrap().text(),
        "~~a~~\n"
    );
}

/// `pandadown:html` is pandoc's `html` with three of its options set.
#[test]
fn html() {
    let text = "# A *b*\n\n$x^2$ and `c`\nnext line\n\n``` python\nprint(1)\n```\n\n| a | b |\n|---|---|\n| 1 | 2 |\n";
    let doc = read(text, "pfm").unwrap();
    let ours = write(&doc, "pandadown:html").unwrap();
    let options = json!({
        "to": "html",
        "html-math-method": {"method": "mathjax"},
        "wrap": "preserve",
        "syntax-highlighting": "none",
    });
    assert_eq!(ours.text(), write_with(&doc, &options).unwrap().text());
    assert_ne!(ours.text(), write(&doc, "html").unwrap().text());

    // a page of its own is pandoc's to write
    for whole in [
        json!({"standalone": true, "metadata": {"title": "T"}}),
        json!({"standalone": true, "include-before-body": [concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")]}),
    ] {
        let mut options = whole;
        options["from"] = "pfm".into();
        options["to"] = "pandadown:html".into();
        let e = convert(&options, Some(b"a")).unwrap_err();
        assert!(e.message.contains("is a fragment"), "{}", e.message);
    }

    let e = read("<p>a</p>", "pandadown:html").unwrap_err();
    assert!(e.message.contains("written, not read"), "{}", e.message);
    let e = write(&doc, "pandadown:html+smart").unwrap_err();
    assert!(
        e.message.contains("no extensions (+smart)"),
        "{}",
        e.message
    );
}

#[test]
fn many_threads_at_once() {
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..20 {
                    assert_eq!(read(TEXT, "pfm").unwrap(), direct("pfm"));
                }
            });
        }
    });
}

#[cfg(feature = "wasm")]
#[test]
fn in_the_directory_sandbox() {
    let options = json!({"from": "pfm", "to": "pandadown:commonmark_x", "standalone": true, "sandbox": {"read": []}});
    let out = convert_with(
        &options,
        Some(TEXT.as_bytes()),
        vec![Filter::func(|doc, c| {
            assert_eq!(c.input_format.as_deref(), Some("pfm"));
            assert_eq!(doc.blocks.len(), direct("pfm").blocks.len());
            Ok(())
        })],
    )
    .unwrap();
    let e = Extensions::from_format("commonmark_x").unwrap();
    assert_eq!(
        out.text(),
        pandadown::to_markdown_with(&direct("pfm"), e, &WriteOptions::default())
    );
    let options = json!({"from": "pfm+nonsense", "to": "html", "sandbox": {"read": []}});
    let e = convert(&options, Some(b"a")).unwrap_err();
    assert!(e.message.contains("nonsense"), "{}", e.message);
}
