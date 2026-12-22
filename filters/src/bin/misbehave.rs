//! A filter that misbehaves, as a code block of the document asks, to show
//! a wasm filter's limits: `spin` runs forever (stopped by a timeout),
//! `hog` takes memory without end (stopped by a memory limit), `write`
//! writes the file it names (exits with status 3 when it can't: a wasm
//! filter's directories are read-only unless given writable), `embed`
//! becomes an image of the file it names, which the filter itself never
//! opens: pandoc does, when it writes the document (what the filter's own
//! limits don't cover), `garble` writes `not a document` instead of the
//! document (what pandoc, or a filter after it in the same exchange, is
//! then given), `flood` and `flood-error` write 512 MiB to its standard
//! output or error (stopped by a memory limit too).
use std::io::Write;

use panir::{Attr, Block, CodeBlock, Ctx, Filter, Image, Inline, Target};

struct Misbehave;

impl Filter for Misbehave {
    fn block(&mut self, b: &mut Block, _: &mut Ctx) -> Option<Vec<Block>> {
        if let Block::CodeBlock(c) = b {
            let CodeBlock { attr, text } = &mut **c;
            if attr.classes.iter().any(|c| c == "spin") {
                let mut n: u64 = 0;
                while std::hint::black_box(n) != u64::MAX {
                    n = n.wrapping_add(1) % (u64::MAX - 1);
                }
            }
            if attr.classes.iter().any(|c| c == "hog") {
                let mut held: Vec<Vec<u8>> = Vec::new();
                loop {
                    held.push(std::hint::black_box(vec![1; 1 << 20]));
                }
            }
            if attr.classes.iter().any(|c| c == "write")
                && let Err(e) = std::fs::write(text.trim(), "written by a wasm filter")
            {
                eprintln!("misbehave: {}: {e}", text.trim());
                std::process::exit(3);
            }
            for (class, out) in [
                ("flood", &mut std::io::stdout() as &mut dyn std::io::Write),
                ("flood-error", &mut std::io::stderr()),
            ] {
                if attr.classes.iter().any(|c| c == class) {
                    // 512 MiB
                    let part = vec![b'x'; 1 << 16];
                    for _ in 0..1 << 13 {
                        if out.write_all(&part).is_err() {
                            std::process::exit(7);
                        }
                    }
                }
            }
            if attr.classes.iter().any(|c| c == "garble") {
                let mut out = std::io::stdout();
                let _ = out.write_all(b"not a document").and_then(|()| out.flush());
                std::process::exit(0);
            }
            if attr.classes.iter().any(|c| c == "embed") {
                let image = Image {
                    attr: Attr::default(),
                    content: Vec::new(),
                    target: Target {
                        url: text.trim().into(),
                        title: "".into(),
                    },
                };
                return Some(vec![Block::Para(vec![Inline::Image(Box::new(image))])]);
            }
        }
        None
    }
}

fn main() {
    panir::filter_with(|doc, conversion| panir::apply_with(doc, &mut Misbehave, conversion));
}
