//! direct-probe: measure what a phone's own developer services can do without
//! the XCTest runner.
//!
//!   direct-probe [--udid U] [--sessions 3] [--rounds 10]   read the element tree and take screenshots
//!   direct-probe drive [--udid U] [--rounds 5]             tap, scroll and type in Settings
//!
//! Neither pairs, installs a developer image or writes to disk, and the report
//! has counts and times only. Without `drive` nothing is sent to the screen.
//! `drive` restarts Settings and uses only that app: see `drive.rs`.
//! Exit codes: 0 everything worked, 1 something failed, 2 a prerequisite is
//! missing or the arguments are wrong.

use direct_probe::drive::{self, Drive};
use direct_probe::phone::{self, Report, Stop};
use std::{process::ExitCode, time::Duration};

const USAGE: &str = "usage: direct-probe [--udid U] [--sessions 1-10] [--rounds 1-50]\n       direct-probe drive [--udid U] [--rounds 1-20]";
const TOTAL_LIMIT: Duration = Duration::from_secs(240);

#[derive(Debug, PartialEq, Eq)]
struct Args {
    drive: bool,
    udid: Option<String>,
    sessions: usize,
    rounds: usize,
}

fn parse(argv: impl IntoIterator<Item = String>) -> Option<Args> {
    let mut argv = argv.into_iter().peekable();
    let drive = argv.next_if(|first| first == "drive").is_some();
    let mut args = Args { drive, udid: None, sessions: 3, rounds: if drive { 5 } else { 10 } };
    while let Some(name) = argv.next() {
        let value = argv.next()?;
        let count = |most| value.parse().ok().filter(|n| (1..=most).contains(n));
        match name.as_str() {
            "--udid" if !value.is_empty() => args.udid = Some(value),
            "--sessions" if !drive => args.sessions = count(10)?,
            "--rounds" => args.rounds = count(if drive { 20 } else { 50 })?,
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

async fn drive(args: &Args) -> ExitCode {
    let mut report = Drive::default();
    let outcome = async {
        let provider = phone::find(args.udid.as_deref()).await?;
        let version = phone::check(&provider).await?;
        println!("iOS {version}, USB, {} rounds", args.rounds);
        drive::drive(&provider, args.rounds, &mut report).await
    }
    .await;
    // Each round: in and back, down and up, typed and deleted; one tap opens the search.
    let twice = args.rounds * 2;
    let lines = [
        ("input-open", &report.input_open, 1),
        ("launch", &report.launch, 1),
        ("tap", &report.tap, twice + 1),
        ("scroll", &report.scroll, twice),
        ("keyboard", &report.keyboard, 1),
        ("typing", &report.typing, twice),
    ];
    for (name, series, planned) in &lines {
        println!("{} (planned {planned})", series.line(name));
    }
    println!("{}", report.read.line("tree"));
    match report.closed {
        Some(Err(what)) => println!("not cleaned up: {what}"),
        Some(Ok(())) => println!("cleaned up: finger lifted, keyboard removed, stream stopped"),
        None => {}
    }
    match outcome {
        Err(Stop::Missing(what)) => {
            println!("not ready: {what}");
            return ExitCode::from(2);
        }
        Err(Stop::Failed(why)) => println!("stopped: {why}"),
        Ok(()) if report.closed == Some(Ok(())) && lines.iter().all(|(_, series, planned)| series.succeeded() == *planned) => {
            return ExitCode::SUCCESS;
        }
        Ok(()) => {}
    }
    ExitCode::from(1)
}

#[tokio::main]
async fn main() -> ExitCode {
    let Some(args) = parse(std::env::args().skip(1)) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if args.drive {
        return drive(&args).await;
    }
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
        assert_eq!(args(""), Some(Args { drive: false, udid: None, sessions: 3, rounds: 10 }));
        assert_eq!(args("--rounds 5 --udid X --sessions 1"), Some(Args { drive: false, udid: Some("X".into()), sessions: 1, rounds: 5 }));
        assert_eq!(args("drive --udid X"), Some(Args { drive: true, udid: Some("X".into()), sessions: 3, rounds: 5 }));
        for wrong in ["drive --sessions 2", "drive --rounds 21", "--rounds 5 drive", "--rounds", "--rounds 0", "--rounds 51", "--sessions x", "--help", "--tap 1"] {
            assert_eq!(args(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_run_that_read_nothing_is_not_a_success() {
        assert!(!print(&Report::default(), &args("").unwrap()));
    }
}
