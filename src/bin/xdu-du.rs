use std::io::{self, Write};

use anyhow::Result;
use clap::Parser;

use xdu::cli::XduDuArgs;
use xdu::du::DuIndex;
use xdu::layout::{Manifest, RootedPath, resolve_existing_prefix};
use xdu::summary::{summary_source, summary_source_s3};
use xdu::{IndexLocator, format_bytes, open_index_marked};

fn fmt_size(bytes: i64, human: bool) -> String {
    if human {
        format_bytes(bytes.max(0) as u64)
    } else {
        bytes.to_string()
    }
}

fn main() -> Result<()> {
    let args = XduDuArgs::parse();
    let (index, conn, claims_summaries) = open_index_marked(&args.index)?;
    let readable = match index {
        IndexLocator::Local(ref path) => {
            Some(xdu::note_unreadable(path, args.partition.as_deref())?)
        }
        _ => None,
    };
    // Only a local index has a manifest naming its crawl root; an S3 index's paths are read
    // as given.
    let manifest = match index {
        IndexLocator::Local(ref path) => Manifest::load(path)?,
        _ => None,
    };
    // Summaries answer only when the marker vouches for every partition's, and the reader can
    // name each partition in its scope; otherwise the file rows do.
    let summaries = match (&index, &readable, &manifest) {
        _ if !claims_summaries => None,
        (IndexLocator::Local(path), Some(readable), Some(m)) => {
            summary_source(path, &readable.partitions, &m.root)
        }
        (IndexLocator::S3(locator), _, _) => {
            summary_source_s3(&conn, locator, args.partition.as_deref())
        }
        _ => None,
    };
    let du = DuIndex {
        conn: &conn,
        index: &index,
        partition: args.partition.as_deref(),
        summaries: summaries.as_ref(),
    };

    let lines = if args.paths.is_empty() && args.summarize {
        vec![du.total()?]
    } else if args.paths.is_empty() {
        du.top_level()?
    } else {
        let mut paths = Vec::with_capacity(args.paths.len());
        for path in &args.paths {
            let shown = match path.trim_end_matches('/') {
                "" => "/",
                p => p,
            };
            let mut stored = shown.to_string();
            if let Some(ref m) = manifest {
                // The root is stored canonicalized, so a path through a symlink is tried again
                // resolved before it is called outside.
                let mut located = (m.locate(shown), shown.to_string());
                if located.0 == RootedPath::Outside
                    && let Some(resolved) = resolve_existing_prefix(shown)
                {
                    located = (m.locate(&resolved), resolved);
                }
                match located {
                    (RootedPath::Snapshot(p), _) => {
                        eprintln!("note: {shown} is read as {p}, its copy in the snapshot indexed");
                        stored = p;
                    }
                    (RootedPath::Inside, resolved) if resolved != shown => {
                        eprintln!("note: {shown} is read as {resolved}, with symlinks resolved");
                        stored = resolved;
                    }
                    (RootedPath::Inside, _) => {}
                    (RootedPath::Outside, _) => {
                        eprintln!("warning: {shown} is outside the index's root {}", m.root);
                    }
                }
            }
            paths.push((shown.to_string(), stored));
        }
        du.paths(&paths)?
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut grand_total: i64 = 0;
    for line in &lines {
        grand_total += line.size;
        writeln!(
            out,
            "{}\t{}",
            fmt_size(line.size, args.human_readable),
            line.label
        )?;
    }
    if args.total {
        writeln!(out, "{}\ttotal", fmt_size(grand_total, args.human_readable))?;
    }
    Ok(())
}
