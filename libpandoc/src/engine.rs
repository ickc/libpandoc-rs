//! pandadown, the second engine: formats read and written in this process,
//! wherever pandoc takes a format (libpandoc 1.20's
//! `pandoc_register_format`, by which pandoc asks for them inside its own
//! runs: filters, templates, the include step and pandoc's other formats
//! work with them as with its own).

use pandadown::{Extension, Extensions, Options, Source, Wrap, WriteOptions};
use serde_json::Value;

use crate::BoxError;

/// The formats of pandadown's, by the names pandoc is given: pfm, which only
/// it has, and those pandoc has too, with the engine's name before them.
/// (`pandadown:html` is written only.)
pub(crate) const FORMATS: [&str; 6] = [
    "pfm",
    "pandadown:pfm",
    "pandadown:commonmark",
    "pandadown:commonmark_x",
    "pandadown:gfm",
    "pandadown:html",
];

/// Read a text or write a document (`input`), as `context` says
/// (`libpandoc.h`, `pandoc_register_format`): pandoc's JSON for a text, a
/// text for pandoc's JSON.
pub(crate) fn answer(input: &[u8], context: &[u8]) -> Result<Vec<u8>, BoxError> {
    let input = std::str::from_utf8(input)?;
    let context: Value = serde_json::from_slice(context)?;
    let format = context["format"].as_str().unwrap_or_default();
    // (pandoc takes a format's name in any case)
    let format = format.to_lowercase();
    let format = format.strip_prefix("pandadown:").unwrap_or(&format);
    if let Some(extensions) = format.strip_prefix("html") {
        if context["call"].as_str() != Some("write") {
            return Err("pandadown:html is written, not read".into());
        }
        if !extensions.is_empty() {
            return Err(format!("pandadown:html has no extensions ({extensions})").into());
        }
        let doc = panir::from_str(input)?;
        // (a document has its metadata only when the output is standalone)
        if context["writer-options"]["template"] == true || !doc.meta.is_empty() {
            return Err("pandadown:html is a fragment: html writes a whole page".into());
        }
        return Ok(pandadown::to_html(&doc).into_bytes());
    }
    let extensions = Extensions::from_format(format)?;
    let columns = |options: &str| {
        let n = context[options]["columns"].as_u64();
        n.and_then(|n| usize::try_from(n).ok()).unwrap_or(72)
    };
    match context["call"].as_str() {
        Some("read") => {
            let mut options = Options::new(extensions);
            // (pandoc expanded the tabs, or was told to keep them)
            options.tab_stop = 0;
            options.columns = columns("reader-options");
            options.sources = sources(&context["sources"]);
            let mut out = Vec::new();
            pandadown::markdown_to_json(input, &options, &mut out)?;
            Ok(out)
        }
        Some("write") => {
            // (it writes a grid table where a pipe table won't do)
            if extensions.is_pfm() && !extensions.has(Extension::GridTables) {
                return Err("pfm is not written without grid_tables".into());
            }
            // citations rendered are written as their text
            let extensions = match context["citeproc"].as_bool() {
                Some(true) => extensions.without(Extension::Citations),
                _ => extensions,
            };
            let options = WriteOptions {
                wrap: match context["writer-options"]["wrap-text"].as_str() {
                    Some("wrap-none") => Wrap::None,
                    Some("wrap-preserve") => Wrap::Preserve,
                    _ => Wrap::Auto,
                },
                columns: columns("writer-options"),
            };
            let doc = panir::from_str(input)?;
            Ok(pandadown::to_markdown_with(&doc, extensions, &options).into_bytes())
        }
        _ => Err("neither to read nor to write".into()),
    }
}

/// The files the text is made of. (`-`, the standard input, is none: its
/// links are as they are.)
fn sources(files: &Value) -> Vec<Source> {
    let files = files.as_array().into_iter().flatten();
    files
        .filter_map(|f| {
            let path = f["name"].as_str()?;
            Some(Source {
                first_line: usize::try_from(f["line"].as_u64()?).ok()?,
                path: if path == "-" { "" } else { path }.to_owned(),
            })
        })
        .collect()
}
