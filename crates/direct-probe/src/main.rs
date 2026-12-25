//! direct-probe: measure how fast and how reliably a phone's own developer
//! services give the element tree and a screenshot, without the XCTest runner.
//!
//!   direct-probe [--udid U] [--sessions 3] [--rounds 10]
//!
//! Read-only: no touches or keys, no pairing, no developer image, no service
//! restarts, nothing written to disk. The report has counts and times only.
//! Exit codes: 0 every read worked, 1 something failed, 2 a prerequisite is
//! missing or the arguments are wrong.

use direct_probe::phone::{self, Report, Stop};
use std::{process::ExitCode, time::Duration};

const USAGE: &str = "usage: direct-probe [--udid U] [--sessions 1-10] [--rounds 1-50]";
const TOTAL_LIMIT: Duration = Duration::from_secs(240);

#[derive(Debug, PartialEq, Eq)]
struct Args {
    udid: Option<String>,
    sessions: usize,
    rounds: usize,
}

fn parse(argv: impl IntoIterator<Item = String>) -> Option<Args> {
    let mut args = Args { udid: None, sessions: 3, rounds: 10 };
    let mut argv = argv.into_iter();
    while let Some(name) = argv.next() {
        let value = argv.next()?;
        let count = |most| value.parse().ok().filter(|n| (1..=most).contains(n));
        match name.as_str() {
            "--udid" if !value.is_empty() => args.udid = Some(value),
            "--sessions" => args.sessions = count(10)?,
            "--rounds" => args.rounds = count(50)?,
            _ => return None,
        }
    }
    Some(args)
}

async fn probe(args: &Args, report: &mut Report) -> Result<(), Stop> {
    let provider = phone::find(args.udid.as_deref()).await?;
    let version = phone::check(&provider).await?;
    println!("iOS {version}, USB, {} connections with {} reads each", args.sessions, args.rounds);
    for _ in 0..args.sessions {
        phone::measure(&provider, args.rounds, report).await?;
    }
    Ok(())
}

/// Prints the report and tells whether every planned read worked.
fn print(report: &Report, args: &Args) -> bool {
    let planned = args.sessions * args.rounds;
    println!("planned: {} connections, {planned} trees, {planned} screenshots", args.sessions);
    let lines = [
        ("tunnel", &report.tunnel, args.sessions),
        ("services", &report.services, args.sessions),
        ("tree-open", &report.tree_connect, args.sessions),
        ("tree", &report.tree, planned),
        ("shot-open", &report.screenshot_connect, args.sessions),
        ("screenshot", &report.screenshot, planned),
    ];
    for (name, series, _) in &lines {
        println!("{}", series.line(name));
    }
    println!("trees skipped: {} empty, {} not asked for", report.empty_trees, report.early_trees);
    if let Some(tree) = &report.last_tree {
        let kinds: Vec<_> = tree.kinds.iter().map(|(kind, count)| format!("{kind} {count}")).collect();
        println!(
            "last tree: {} elements, {} with a label, {} with a frame, depth {} ({})",
            tree.elements, tree.labelled, tree.with_frame, tree.depth, kinds.join(", ")
        );
    }
    lines.iter().all(|(_, series, planned)| series.succeeded() == *planned)
}

#[tokio::main]
async fn main() -> ExitCode {
    let Some(args) = parse(std::env::args().skip(1)) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let mut report = Report::default();
    let outcome = tokio::time::timeout(TOTAL_LIMIT, probe(&args, &mut report)).await;
    if let Ok(Err(Stop::Missing(what))) = &outcome {
        println!("not ready: {what}");
        if report.tree.succeeded() > 0 {
            print(&report, &args);
        }
        return ExitCode::from(2);
    }
    let complete = print(&report, &args);
    match outcome {
        Ok(Err(Stop::Failed(why))) => println!("stopped: {why}"),
        Err(_) => println!("stopped: over the {} s limit", TOTAL_LIMIT.as_secs()),
        _ if complete => return ExitCode::SUCCESS,
        _ => {}
    }
    ExitCode::from(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Option<Args> {
        parse(line.split_whitespace().map(String::from))
    }

    #[test]
    fn arguments_have_defaults_and_bounds() {
        assert_eq!(args(""), Some(Args { udid: None, sessions: 3, rounds: 10 }));
        assert_eq!(args("--rounds 5 --udid X --sessions 1"), Some(Args { udid: Some("X".into()), sessions: 1, rounds: 5 }));
        for wrong in ["--rounds", "--rounds 0", "--rounds 51", "--sessions x", "--help", "--tap 1"] {
            assert_eq!(args(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_run_that_read_nothing_is_not_a_success() {
        assert!(!print(&Report::default(), &args("").unwrap()));
    }
}
