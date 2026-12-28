//! iphone-use-direct: drives the phone without the XCTest runner.
//!
//!   iphone-use-direct serve --token-file FILE [--udid UDID] [--port 8100]
//!
//! Serves the runner's HTTP protocol on this Mac only (127.0.0.1). Point the
//! daemon at it with `IPHONE_USE_RUNNER_URL` and `IPHONE_USE_RUNNER_MANAGED=false`;
//! FILE is the daemon's `runner-token`. The phone must be connected by USB,
//! trust this Mac, have Developer Mode on and its developer image mounted.

use direct::{device::Device, http::Server};
use std::{path::PathBuf, process::ExitCode};
use tokio::{net::TcpListener, signal::unix::{SignalKind, signal}};

#[derive(Debug, PartialEq)]
struct Args {
    udid: Option<String>,
    port: u16,
    token_file: PathBuf,
}

fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut args = args.into_iter();
    match args.next().as_deref() {
        Some("serve") => {}
        Some(other) => return Err(format!("unknown command {other}")),
        None => return Err("missing command: serve".into()),
    }
    let (mut udid, mut port, mut token_file) = (None, 8100, None);
    while let Some(flag) = args.next() {
        let mut value = || args.next().filter(|value| !value.is_empty()).ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--udid" => udid = Some(value()?),
            "--port" => port = value()?.parse().map_err(|_| "--port must be a port number")?,
            "--token-file" => token_file = Some(value()?.into()),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(Args { udid, port, token_file: token_file.ok_or("--token-file is missing")? })
}

async fn serve(args: Args) -> std::io::Result<()> {
    if ipu_core::runner_auth::read_token_file(&args.token_file).is_none() {
        eprintln!("warning: the token file has no valid token yet; every request is refused until it does");
    }
    let listener = TcpListener::bind(("127.0.0.1", args.port)).await?;
    let (mut stop, mut end) = (signal(SignalKind::interrupt())?, signal(SignalKind::terminate())?);
    let server = Server::new(Device::new(args.udid), args.token_file);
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
            eprintln!("error: {why}\nusage: iphone-use-direct serve --token-file FILE [--udid UDID] [--port 8100]");
            return ExitCode::from(2);
        }
    };
    match serve(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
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
        let given = args("serve --udid U --port 8200 --token-file /t").unwrap();
        assert_eq!(given, Args { udid: Some("U".into()), port: 8200, token_file: "/t".into() });
        assert_eq!(args("serve --token-file /t").unwrap().port, 8100);
        for bad in ["", "run", "serve", "serve --token-file", "serve --token-file /t --port x", "serve --token-file /t --host 0.0.0.0"] {
            assert!(args(bad).is_err(), "{bad}");
        }
    }
}
