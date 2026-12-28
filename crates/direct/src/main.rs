//! iphone-use-direct: drives the phone without the XCTest runner.
//!
//!   iphone-use-direct mount [--udid UDID] [--accept-download]
//!   iphone-use-direct serve --token-file FILE [--udid UDID] [--port 8100]
//!
//! `mount` gives the phone Apple's developer disk image, which it needs once
//! after every restart. It comes from Xcode if that is installed, else from a
//! download the user has to agree to.
//!
//! `serve` serves the runner's HTTP protocol on this Mac only (127.0.0.1). Point the
//! daemon at it with `IPHONE_USE_RUNNER_URL` and `IPHONE_USE_RUNNER_MANAGED=false`;
//! FILE is the daemon's `runner-token`. The phone must be connected by USB,
//! trust this Mac, have Developer Mode on and its developer image mounted.

use direct::{device::Device, http::Server, image, phone::{Phone as _, Trouble}};
use std::{io::{IsTerminal as _, Write as _}, path::PathBuf, process::ExitCode};
use tokio::{net::TcpListener, signal::unix::{SignalKind, signal}};

const USAGE: &str = "usage: iphone-use-direct mount [--udid UDID] [--accept-download]
       iphone-use-direct serve --token-file FILE [--udid UDID] [--port 8100]";

#[derive(Debug, PartialEq)]
enum Args {
    Mount { udid: Option<String>, accepted: bool },
    Serve { udid: Option<String>, port: u16, token_file: PathBuf },
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = args.into_iter();
    let serve = match args.next().as_deref() {
        Some("serve") => true,
        Some("mount") => false,
        Some(other) => return Err(format!("unknown command {other}")),
        None => return Err("missing command".into()),
    };
    let (mut udid, mut port, mut token_file, mut accepted) = (None, 8100, None, false);
    while let Some(flag) = args.next() {
        let mut value = || args.next().filter(|value| !value.is_empty()).ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--udid" => udid = Some(value()?),
            "--port" if serve => port = value()?.parse().map_err(|_| "--port must be a port number")?,
            "--token-file" if serve => token_file = Some(value()?.into()),
            "--accept-download" if !serve => accepted = true,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if !serve { return Ok(Args::Mount { udid, accepted }) }
    Ok(Args::Serve { udid, port, token_file: token_file.ok_or("--token-file is missing")? })
}

/// Only a clear yes counts.
fn agreed(answer: &str) -> bool {
    matches!(answer.trim().to_lowercase().as_str(), "y" | "yes")
}

fn ask() -> Result<bool, String> {
    if !std::io::stdin().is_terminal() {
        return Err("nothing was downloaded; to agree, run this again with --accept-download".into());
    }
    print!("Download it? [y/N] ");
    std::io::stdout().flush().map_err(|error| error.to_string())?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).map_err(|error| error.to_string())?;
    Ok(agreed(&answer))
}

fn plain(trouble: Trouble) -> String {
    match trouble { Trouble::Unread(why) | Trouble::NotSent(why) | Trouble::MaybeSent(why) => why }
}

async fn mount(udid: Option<String>, accepted: bool) -> Result<(), String> {
    let mut phone = Device::new(udid);
    if phone.locked().await.map_err(plain)? { return Err("the phone is locked; unlock it and run this again".into()) }
    if !phone.developer_mode().await.map_err(plain)? {
        return Err("Developer Mode is off. On the phone open Settings > Privacy & Security > Developer Mode, switch it on, let the phone restart, then run this again".into());
    }
    if phone.image_mounted().await.map_err(plain)? {
        println!("the developer image is already mounted");
        return Ok(());
    }
    let folder = image::default_folder().ok_or("HOME is not set")?;
    let image = match image::from_xcode().await.or_else(|| image::from_folder(&folder)) {
        Some(image) => image,
        None => {
            println!("{}", image::notice(&folder));
            if !accepted && !ask()? { return Err("nothing was downloaded".into()) }
            println!("downloading");
            image::download(&folder).await?
        }
    };
    println!("mounting; keep the phone connected and unlocked");
    phone.mount(&image).await.map_err(plain)?;
    println!("the developer image is mounted; the phone keeps it until it restarts");
    Ok(())
}

async fn serve(udid: Option<String>, port: u16, token_file: PathBuf) -> std::io::Result<()> {
    if ipu_core::runner_auth::read_token_file(&token_file).is_none() {
        eprintln!("warning: the token file has no valid token yet; every request is refused until it does");
    }
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let (mut stop, mut end) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
    let server = Server::new(Device::new(udid), token_file);
    println!("listening on http://{}", listener.local_addr()?);
    let result = tokio::select! {
        result = axum::serve(listener, server.router()).into_future() => result,
        () = server.rest_when_idle() => Ok(()),
        _ = stop.recv() => Ok(()),
        _ = end.recv() => Ok(()),
    };
    // No finger, keyboard or stream may stay behind on the phone.
    server.close().await;
    result
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = match parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(why) => {
            eprintln!("error: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let result = match args {
        Args::Mount { udid, accepted } => mount(udid, accepted).await,
        Args::Serve { udid, port, token_file } => serve(udid, port, token_file).await.map_err(|error| error.to_string()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("error: {why}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Result<Args, String> {
        parse(line.split_whitespace().map(String::from))
    }

    #[test]
    fn options() {
        let serve = |udid: Option<&str>, port| Args::Serve { udid: udid.map(String::from), port, token_file: "/t".into() };
        assert_eq!(args("serve --udid U --port 8200 --token-file /t").unwrap(), serve(Some("U"), 8200));
        assert_eq!(args("serve --token-file /t").unwrap(), serve(None, 8100));
        assert_eq!(args("mount").unwrap(), Args::Mount { udid: None, accepted: false });
        assert_eq!(args("mount --accept-download").unwrap(), Args::Mount { udid: None, accepted: true });
        for bad in ["", "run", "serve", "serve --token-file", "serve --token-file /t --port x", "serve --token-file /t --host 0.0.0.0", "mount --port 1", "serve --token-file /t --accept-download"] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_a_clear_yes_is_a_yes() {
        assert!(agreed("y\n") && agreed(" Yes "));
        assert!(!agreed("") && !agreed("\n") && !agreed("n") && !agreed("ok then"));
    }
}
