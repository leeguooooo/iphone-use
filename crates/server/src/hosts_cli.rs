//! `iphone-use hosts …`: let agents on one computer drive phones on another.
//! `invite`, `allowed` and `revoke` run on the Mac with the phones; `add`,
//! `list`, `check` and `remove` on the computer with the agent.

use anyhow::{bail, ensure, Context, Result};
use clap::Subcommand;
use iphone_use_mcp::hosts::{self, Hosts, Invite, InvitePhone, Phone};
use serde_json::{json, Value};

use crate::onboarding::Target;

#[derive(Subcommand, Debug)]
pub enum HostsAction {
    /// On the Mac with the phones: print a one-time invite for another computer.
    Invite {
        /// Only this phone (an instance name; repeat for more). Default: all.
        #[arg(long = "instance", value_name = "INSTANCE")]
        instances: Vec<String>,
        /// Print only the invite text.
        #[arg(long)]
        plain: bool,
    },
    /// Add another computer's phones, with the invite it printed.
    Add {
        /// The invite. '-' reads it from stdin.
        #[arg(required_unless_present_any = ["ssh", "url"], conflicts_with_all = ["ssh", "url"])]
        invite: Option<String>,
        /// The name to use here (default: the other computer's own name).
        #[arg(long = "as", value_name = "LABEL")]
        label: Option<String>,
        /// Fetch the invite over ssh instead of pasting it.
        #[arg(long, value_name = "[USER@]HOST", conflicts_with = "url")]
        ssh: Option<String>,
        /// Add one phone by address, for an iphone-use too old for invites.
        #[arg(long, requires = "token_file", requires = "label")]
        url: Option<String>,
        /// That daemon's agent token (or password) in FILE ('-' reads stdin).
        #[arg(long, value_name = "FILE", requires = "url")]
        token_file: Option<String>,
    },
    /// List the phones on other computers.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Ask each phone's daemon whether it can be reached. Exit 0 when all can.
    Check,
    /// Forget a computer and give up the access it granted.
    Remove {
        label: String,
        /// Forget it even when it cannot be told to end the access.
        #[arg(long)]
        force: bool,
    },
    /// On the Mac with the phones: which computers have access.
    Allowed,
    /// On the Mac with the phones: end a computer's access (an id from 'allowed').
    Revoke { id: String },
}

pub fn run(action: Option<HostsAction>) -> Result<i32> {
    match action.unwrap_or(HostsAction::List { json: false }) {
        HostsAction::Invite { instances, plain } => invite(&instances, plain),
        HostsAction::Allowed => allowed(),
        HostsAction::Revoke { id } => revoke(&id),
        HostsAction::Add { invite, label, ssh, url, token_file } => {
            if let (Some(url), Some(file), Some(label)) = (url, token_file, &label) {
                return add_by_token(&url, &file, label);
            }
            let text = match (invite, ssh) {
                (_, Some(host)) => invite_over_ssh(&host)?,
                (Some(text), None) if text == "-" => read_stdin()?,
                (Some(text), None) => text,
                (None, None) => bail!("paste the invite, or use --ssh"),
            };
            add(&Invite::decode(&text)?, label)
        }
        HostsAction::List { json } => list(json),
        HostsAction::Check => check(),
        HostsAction::Remove { label, force } => remove(&label, force),
    }
}

fn block<F: std::future::Future>(future: F) -> Result<F::Output> {
    Ok(tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(future))
}

fn read_stdin() -> Result<String> {
    let mut text = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin().lock(), &mut text)?;
    Ok(text)
}

fn store() -> Result<(std::path::PathBuf, Hosts)> {
    let path = hosts::store_path()?;
    let store = hosts::load(&path)?;
    Ok((path, store))
}

/// The store to change, and the lock to keep until it is saved.
fn store_to_change() -> Result<(std::fs::File, std::path::PathBuf, Hosts)> {
    let lock = hosts::lock(&hosts::store_path()?)?;
    let (path, store) = store()?;
    Ok((lock, path, store))
}

/// The installed instances, or the ones asked for.
fn targets(names: &[String]) -> Result<Vec<Target>> {
    let names = if names.is_empty() { iphone_use_mcp::installed_instances()? } else { names.to_vec() };
    ensure!(!names.is_empty(), "no iphone-use is installed on this computer; run this on the Mac with the phone");
    names.iter().map(|name| Target::installed(name)).collect()
}

fn invite(names: &[String], plain: bool) -> Result<i32> {
    let (mut phones, mut minutes) = (Vec::new(), 10);
    for target in targets(names)? {
        let name = target.instance.name.clone();
        let answer = match target.request(reqwest::Method::POST, "/agent/host-invite", Some(json!({}))) {
            Ok((200, answer)) => answer,
            Ok((404, _)) => { eprintln!("- {name}: skipped, its daemon is older than this command; run iphone-use upgrade"); continue }
            Ok((code, answer)) => { eprintln!("- {name}: skipped, {}", answer["hint"].as_str().map(str::to_string).unwrap_or(format!("HTTP {code}"))); continue }
            Err(error) => { eprintln!("- {name}: skipped, {error:#}"); continue }
        };
        minutes = answer["expires_in_secs"].as_u64().unwrap_or(600) / 60;
        phones.push(InvitePhone {
            instance: name,
            code: answer["code"].as_str().context("no code in the answer")?.into(),
            key: answer["key"].as_str().context("no key in the answer")?.into(),
            urls: serde_json::from_value(answer["urls"].clone())?,
        });
    }
    ensure!(!phones.is_empty(), "no phone here can be shared yet (see above)");
    let names: Vec<String> = phones.iter().map(|phone| phone.instance.clone()).collect();
    let text = Invite { computer: hosts::computer_name(), id: hosts::computer_id()?, phones }.encode();
    if plain {
        println!("{text}");
        return Ok(0);
    }
    println!("On the other computer, run this within {minutes} minutes (it works once, and gives full control of {}):\n\n  iphone-use hosts add {text}\n", names.join(", "));
    println!("See who has access: iphone-use hosts allowed");
    Ok(0)
}

fn invite_over_ssh(host: &str) -> Result<String> {
    ensure!(!host.starts_with('-') && !host.trim().is_empty(), "invalid ssh host");
    let output = std::process::Command::new("ssh")
        .args(["-o", "ConnectTimeout=10", "--", host, "PATH=\"$HOME/.local/bin:$PATH\" iphone-use hosts invite --plain"])
        .stderr(std::process::Stdio::inherit())
        .output()
        .context("cannot run ssh")?;
    ensure!(output.status.success(), "{host} gave no invite (see above); it needs this version of iphone-use or newer");
    // A login shell may print a greeting first.
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or_default().to_string())
}

fn add(invite: &Invite, label: Option<String>) -> Result<i32> {
    let (_lock, path, mut store) = store_to_change()?;
    let label = label.unwrap_or_else(|| hosts::label_from(&invite.computer));
    // Before a code is spent.
    ensure!(hosts::split_name(&format!("{label}/x")).is_some(), "a label is lowercase letters, digits and '-', starting with a letter");
    store.check_label(&label, &invite.id)?;
    let mut failed = 0;
    for invited in &invite.phones {
        let name = format!("{label}/{}", invited.instance);
        match block(hosts::redeem(invited))? {
            Ok(phone) => {
                let old = store.put(&label, &invite.computer, &invite.id, phone)?;
                // Saved one by one: the code is spent.
                hosts::save(&path, &store)?;
                if let Some(old) = old { let _ = block(hosts::give_up(&old))?; }
                println!("✓ {name}");
            }
            Err(error) => {
                failed += 1;
                println!("✗ {name}: {error:#}");
            }
        }
    }
    if failed < invite.phones.len() {
        println!("\nAgents here can use them now: phone_instances lists them, and instance:\"{label}/…\" picks one.");
    }
    Ok(i32::from(failed > 0))
}

fn add_by_token(url: &str, file: &str, label: &str) -> Result<i32> {
    let token = if file == "-" { read_stdin()? } else { std::fs::read_to_string(file).with_context(|| format!("cannot read {file}"))? };
    let token = token.trim().to_string();
    ensure!(!token.is_empty(), "the token is empty");
    let url = url.trim_end_matches('/').to_string();
    ensure!(url.starts_with("http://") || url.starts_with("https://"), "the address must start with http:// or https://");
    let mut phone = Phone { instance: "default".into(), urls: vec![url.clone()], token, key: None };
    let status = block(async { hosts::connect(&phone, "hosts", None).await.map_err(anyhow::Error::from)?.status().await })?
        .context("that daemon did not accept the address and token")?;
    if let Some(name) = status.extra.get("instance").and_then(Value::as_str) { phone.instance = name.into(); }
    let name = format!("{label}/{}", phone.instance);
    ensure!(hosts::split_name(&name).is_some(), "a label is lowercase letters, digits and '-', starting with a letter");
    let (_lock, path, mut store) = store_to_change()?;
    // Only its address says which computer this is.
    ensure!(store.phone(&name).is_none_or(|old| old.urls == phone.urls),
        "{name} is already in use for another address; choose a different label, or run iphone-use hosts remove {label} first");
    store.put(label, label, "", phone)?;
    hosts::save(&path, &store)?;
    println!("✓ {name}");
    Ok(0)
}

fn list(as_json: bool) -> Result<i32> {
    let (_, store) = store()?;
    if as_json {
        let rows: Vec<Value> = store.phones().map(|(name, phone)| json!({"instance": name, "urls": phone.urls})).collect();
        println!("{}", serde_json::to_string_pretty(&rows)?);
    } else if store.hosts.is_empty() {
        println!("No phones on other computers yet. On the Mac with the phone run: iphone-use hosts invite");
    } else {
        for (name, phone) in store.phones() { println!("{name}  {}", phone.urls.join("  ")); }
    }
    Ok(0)
}

fn check() -> Result<i32> {
    let (_, store) = store()?;
    let mut failed = false;
    for (name, phone) in store.phones() {
        let result = block(async {
            let client = hosts::connect(phone, "hosts", None).await.map_err(anyhow::Error::from)?;
            let status = client.status().await?;
            anyhow::Ok((client.base_url().to_string(), status))
        })?;
        match result {
            Ok((url, status)) => println!("✓ {name}  {}  via {url}",
                if status.drivable == Some(true) { "ready" } else if status.released == Some(true) { "idle, starts on use" } else { "reachable, phone not ready" }),
            Err(error) => {
                failed = true;
                let error = format!("{error:#}");
                println!("✗ {name}  {}", if error.contains("401") { hosts::ACCESS_ENDED } else { &error })
            }
        }
    }
    if store.hosts.is_empty() { return list(false); }
    Ok(i32::from(failed))
}

fn remove(label: &str, force: bool) -> Result<i32> {
    let (_lock, path, mut store) = store_to_change()?;
    let index = store.hosts.iter().position(|host| host.label == label).with_context(|| format!("no computer named {label}"))?;
    let mut kept = Vec::new();
    for phone in std::mem::take(&mut store.hosts[index].phones) {
        // One added by address holds that daemon's own token: nothing to give up.
        if phone.key.is_none() { continue; }
        if let Err(error) = block(hosts::give_up(&phone))? {
            println!("✗ {label}/{}: its access there was not ended: {error:#}", phone.instance);
            // Its credential is what a second try needs.
            if !force { kept.push(phone); }
        }
    }
    let done = kept.is_empty();
    if done { store.hosts.remove(index); } else { store.hosts[index].phones = kept; }
    hosts::save(&path, &store)?;
    if done {
        println!("✓ {label} removed here");
        return Ok(0);
    }
    println!("Run this again when that computer answers, or add --force to forget it here and end the access there with iphone-use hosts revoke.");
    Ok(1)
}

fn allowed() -> Result<i32> {
    let (mut any, mut failed) = (false, false);
    for target in targets(&[])? {
        match target.request(reqwest::Method::GET, "/agent/host-grants", None) {
            Ok((200, answer)) => for grant in answer["computers"].as_array().into_iter().flatten() {
                any = true;
                println!("{}  {}  {}", grant["id"].as_str().unwrap_or("?"), target.instance.name, grant["name"].as_str().unwrap_or("?"));
            },
            Ok((code, _)) => { failed = true; eprintln!("- {}: HTTP {code}", target.instance.name) }
            Err(error) => { failed = true; eprintln!("- {}: {error:#}", target.instance.name) }
        }
    }
    if !any && !failed { println!("No other computer has access."); }
    Ok(i32::from(failed))
}

fn revoke(id: &str) -> Result<i32> {
    let mut failed = false;
    for target in targets(&[])? {
        match target.request(reqwest::Method::POST, "/agent/host-grants/revoke", Some(json!({"id": id}))) {
            Ok((200, _)) => { println!("✓ access to {} ended", target.instance.name); return Ok(0) }
            Ok((404, _)) => {}
            Ok((code, _)) => { failed = true; eprintln!("- {}: HTTP {code}", target.instance.name) }
            Err(error) => { failed = true; eprintln!("- {}: {error:#}", target.instance.name) }
        }
    }
    bail!(if failed { "not revoked: a daemon above did not answer" } else { "no computer with that id; see iphone-use hosts allowed" })
}
