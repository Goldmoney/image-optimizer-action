//! Markdown report for the job summary and the PR comment.

use crate::run::{FileResult, Item, Totals};

/// Hidden marker that identifies our PR comment so it is updated, not duplicated.
pub const MARKER: &str = "<!-- image-optimizer-action -->";

/// GitHub rejects comments over 65,536 characters; stay well below.
const MAX_ROWS: usize = 150;

pub fn size(b: u64) -> String {
    match b {
        b if b >= 1024 * 1024 => format!("{:.1} MB", b as f64 / (1024.0 * 1024.0)),
        b if b >= 1024 => format!("{:.0} KB", b as f64 / 1024.0),
        b => format!("{b} B"),
    }
}

fn pct(before: u64, after: u64) -> String {
    if before == 0 {
        return "–".into();
    }
    format!("−{:.0}%", 100.0 * (1.0 - after as f64 / before as f64))
}

/// Escape for a table cell / inline code.
fn cell(s: &str) -> String {
    s.replace('|', "\\|").replace('`', "'")
}

pub struct Context<'a> {
    /// Default target (from config/inputs), shown in the header.
    pub target: f64,
    /// Extra line under the summary (e.g. what was committed, or why not).
    pub note: Option<&'a str>,
    /// Whether the optimized files were actually written/committed.
    pub applied: bool,
}

pub fn markdown(results: &[FileResult], ctx: &Context) -> String {
    let t = Totals::of(results);
    let mut s = format!("{MARKER}\n### Image optimizer\n\n");
    if t.optimized > 0 {
        let what = if t.optimized == 1 { "image" } else { "images" };
        let lead = if ctx.applied {
            format!("Optimized **{}** {what}", t.optimized)
        } else {
            format!("**{}** {what} can be optimized", t.optimized)
        };
        s += &format!(
            "{lead}: {} → {} (**{}**), keeping SSIMULACRA2 ≥ {} at display size.\n",
            size(opt_before(results)),
            size(opt_after(results)),
            pct(opt_before(results), opt_after(results)),
            ctx.target
        );
    } else if t.kept + t.already_final + t.skipped + t.failed == 0 {
        s += "No images to optimize.\n";
    } else {
        s += "No image needed changes.\n";
    }
    if let Some(n) = ctx.note {
        s += &format!("\n{n}\n");
    }

    let mut opt: Vec<&FileResult> = results.iter().filter(|r| matches!(r.item, Item::Optimized { .. })).collect();
    opt.sort_by_key(|r| match &r.item {
        Item::Optimized { report, data } => std::cmp::Reverse(report.orig_bytes as i64 - data.len() as i64),
        _ => unreachable!(),
    });
    if !opt.is_empty() {
        s += "\n| File | Before | After | Saved | Score | Encoder |\n|---|---:|---:|---:|---:|---|\n";
        for r in opt.iter().take(MAX_ROWS) {
            let Item::Optimized { report, data } = &r.item else { unreachable!() };
            let c = report.chosen.as_ref().unwrap();
            let score = if report.dpr > 1.0 {
                format!("{:.1} (full {:.1})", c.scores.eff, c.scores.full)
            } else if c.q.is_none() {
                "lossless".into()
            } else {
                format!("{:.1}", c.scores.eff)
            };
            let enc = match c.q {
                Some(q) => format!("{} q{q:.0}", c.codec),
                None => c.codec.to_string(),
            };
            let dpr = if report.dpr > 1.0 { format!(" · {}×", report.dpr) } else { String::new() };
            s += &format!(
                "| `{}` | {} | {} | {} | {} | {}{} |\n",
                cell(&r.key),
                size(report.orig_bytes as u64),
                size(data.len() as u64),
                pct(report.orig_bytes as u64, data.len() as u64),
                score,
                enc,
                dpr
            );
        }
        if opt.len() > MAX_ROWS {
            s += &format!("\n…and {} more (see the job summary for the full list).\n", opt.len() - MAX_ROWS);
        }
    }

    let other: Vec<String> = results
        .iter()
        .filter_map(|r| {
            let why = match &r.item {
                Item::Kept { .. } => "kept: smaller version would save too little".to_string(),
                Item::Final(_) => "already optimized".to_string(),
                Item::Copy { from, .. } => format!("same content as `{}`", cell(from)),
                Item::SkippedByConfig => "skipped by config".to_string(),
                Item::TooSmall(why) => why.clone(),
                Item::Failed(e) => format!("not processed: {}", cell(e)),
                _ => return None,
            };
            Some(format!("- `{}`: {why}", cell(&r.key)))
        })
        .collect();
    if !other.is_empty() {
        let n = other.len();
        s += &format!("\n<details><summary>{n} other {}</summary>\n\n", if n == 1 { "file" } else { "files" });
        for line in other.iter().take(MAX_ROWS) {
            s += line;
            s += "\n";
        }
        if n > MAX_ROWS {
            s += &format!("- …and {} more\n", n - MAX_ROWS);
        }
        s += "\n</details>\n";
    }
    s
}

fn opt_before(rs: &[FileResult]) -> u64 {
    rs.iter()
        .filter_map(|r| match &r.item {
            Item::Optimized { report, .. } => Some(report.orig_bytes as u64),
            _ => None,
        })
        .sum()
}

fn opt_after(rs: &[FileResult]) -> u64 {
    rs.iter()
        .filter_map(|r| match &r.item {
            Item::Optimized { data, .. } => Some(data.len() as u64),
            _ => None,
        })
        .sum()
}
