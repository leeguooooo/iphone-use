//! `iphone-use-mcp` — MCP stdio server wrapping the iphone-use daemon's
//! agent HTTP API.
//!
//! # Usage
//!
//! ```
//! IPHONE_USE_URL=http://192.168.1.x:44321 \
//! IPHONE_USE_TOKEN=your-password \
//!   iphone-use-mcp
//! ```
//!
//! The process speaks the Model Context Protocol over stdin/stdout.  Add it to
//! your MCP client (Claude Desktop, Claude Code, etc.) as a stdio server — see
//! `crates/mcp/README.md` for the exact config snippet. `--listen ADDR` serves
//! the same tools over MCP streamable HTTP at `http://ADDR/mcp` instead.

use clap::{Parser, Subcommand};
use rmcp::{transport::stdio, ServiceExt};
use std::path::PathBuf;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};


use iphone_use_mcp::{client, compat, contrib, flow, hosts, http, jev, registry, schedule, server, suite};

const JEV_MODEL_ENV: &str = "Model environment:\n  TYPESAFE_API_KEY     Jev provider/gateway key (or ~/.config/typesafe/key)\n  TYPESAFE_BASE_URL    Versioned Jev-compatible base, default https://api.typesafe.ai/v1\n                      Include /v1 or your gateway prefix; /systemone is appended.\n                      Whitespace/trailing slashes are trimmed; empty uses the default.\n  TYPESAFE_MODEL       Jev model name, default jev-latest\n  TEXT_MODEL_API_KEY   Separate text-generation key (or ~/.config/openrouter/key)\n  TEXT_MODEL_BASE_URL  Separate text-generation base\n  TEXT_MODEL           Text-generation model name";

#[derive(Debug, Parser)]
#[command(
    name = "iphone-use-mcp",
    about = "MCP bridge and deterministic flow runner for iphone-use"
)]
struct Cli {
    /// Free-form identity tag shown in `ps` output (issue #46). The server
    /// ignores the value; passing e.g. `--label my-project` from your MCP
    /// client config makes each of many otherwise-identical resident
    /// `iphone-use-mcp` processes attributable to its session/project.
    #[arg(long, value_name = "TAG")]
    label: Option<String>,
    /// Serve MCP over streamable HTTP at http://ADDR/mcp instead of stdio,
    /// e.g. `--listen 127.0.0.1:8765`. Clients must send `Authorization:
    /// Bearer $IPHONE_USE_MCP_TOKEN` when it is set; a non-loopback address
    /// is refused without it.
    #[arg(long, value_name = "ADDR")]
    listen: Option<std::net::SocketAddr>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Validate or run a saved, versioned multi-step flow.
    Flow {
        #[command(subcommand)]
        command: FlowCommand,
    },
    /// Run a test suite (YAML or JSON): setup, then cases of steps and
    /// assertions. Exit 0 all passed, 1 a case failed, 2 the suite is
    /// invalid or the phone cannot be driven. See docs/testing.md.
    Test {
        /// Suite file (`.yaml`, `.yml` or `.json`).
        suite: String,
        /// Print the full report as JSON.
        #[arg(long)]
        json: bool,
        /// Also write a JUnit XML report here.
        #[arg(long, value_name = "FILE")]
        junit: Option<PathBuf>,
        /// Required for suites that send, publish, pay or delete.
        #[arg(long)]
        confirm: bool,
        /// Where failed cases leave their evidence
        /// (default ./iphone-use-test-artifacts).
        #[arg(long = "artifacts-dir", value_name = "DIR")]
        artifacts_dir: Option<PathBuf>,
        /// Phone owner name for this run (X-Phone-Owner).
        #[arg(long)]
        owner: Option<String>,
        /// Only parse and validate; never contacts the daemon.
        #[arg(long)]
        validate: bool,
        /// Resume at case N (1-based), or at step M of case N with N:M
        /// (skips setup: the phone must already be on that screen). A failed
        /// case prints its own resume point.
        #[arg(long, value_name = "N[:M]")]
        from: Option<String>,
        /// Run a failed case again up to N times (at most 10); the report
        /// says which attempt passed.
        #[arg(long, value_name = "N", default_value_t = 0)]
        retries: u32,
    },
    /// Scheduled flows and test suites, run by the daemon.
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommand,
    },
    /// Fast phone agent: TypeSafe's Jev picks each step from the screen's
    /// element table (needs TYPESAFE_API_KEY or ~/.config/typesafe/key; text
    /// fields also TEXT_MODEL_API_KEY or ~/.config/openrouter/key).
    #[command(after_help = JEV_MODEL_ENV)]
    Jev {
        #[command(subcommand)]
        command: JevCommand,
    },
}

#[derive(Debug, Subcommand)]
enum ScheduleCommand {
    /// Schedule a flow or a suite on a 5-field cron line (local time).
    Add {
        /// e.g. "0 9 * * 1-5" (weekdays 9:00), "*/30 * * * *", "@daily".
        #[arg(long)]
        cron: String,
        /// Registry id or flow file to run.
        #[arg(long, conflicts_with = "test")]
        flow: Option<String>,
        /// Test suite file to run.
        #[arg(long)]
        test: Option<String>,
        /// Flow input in KEY=VALUE form (stored with the schedule).
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
        /// Allow a job that sends, publishes, pays or deletes to run unattended.
        #[arg(long)]
        confirm: bool,
        #[arg(long)]
        name: Option<String>,
        /// POST a JSON event here when a run fails or is missed.
        #[arg(long)]
        webhook: Option<String>,
        /// Minutes after the planned start a run may still start (default 60).
        #[arg(long)]
        window_mins: Option<u32>,
        /// Start each run at a random time up to this many minutes after the
        /// cron minute (0-60, shorter than the gap between runs; default 0).
        #[arg(long)]
        jitter_mins: Option<u32>,
    },
    /// Change a schedule: its random start delay (--jitter-mins).
    Update {
        id: String,
        /// Random start delay in minutes, 0-60 (0 starts on the cron minute).
        #[arg(long)]
        jitter_mins: u32,
    },
    /// List schedules with their next and last run.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Show recent runs (of one schedule, or all).
    Runs {
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Queue a run now.
    Run { id: String },
    /// Pause a schedule.
    Disable { id: String },
    /// Resume a paused schedule.
    Enable { id: String },
    /// Delete a schedule and its run history.
    Rm { id: String },
}

#[derive(Debug, Subcommand)]
enum JevCommand {
    /// Pursue one goal on the phone until DONE, BLOCKED or --max-steps.
    #[command(after_help = JEV_MODEL_ENV)]
    Run {
        /// What to achieve, in plain language.
        #[arg(long)]
        goal: String,
        /// Bundle id to launch first, e.g. com.apple.Preferences.
        #[arg(long)]
        app: Option<String>,
        #[arg(long, default_value_t = jev::DEFAULT_MAX_STEPS)]
        max_steps: usize,
    },
}

#[derive(Debug, Subcommand)]
enum FlowCommand {
    /// Validate a flow file or installed registry flow offline (no daemon, no phone).
    Validate {
        /// JSON flow file, or a registry id such as `health/export-all`.
        target: String,
    },
    /// Print the daemon's recorded action trail as a draft flow (typed text
    /// becomes named inputs). Ask the user before keeping it.
    Draft {
        /// Write the draft flow to this new file and validate it.
        #[arg(long)]
        out: Option<String>,
    },
    /// Run a flow and check what it read against its recorded result shape
    /// (`~/.iphone-use/flow-fixtures/`): exit 1 when an output went missing,
    /// changed type, or came back an empty list.
    Verify {
        /// JSON flow file, or a registry id such as `health/export-all`.
        target: String,
        /// Ephemeral flow input in KEY=VALUE form. Repeat for multiple inputs.
        #[arg(long = "input")]
        inputs: Vec<String>,
        /// Required for side_effect flows.
        #[arg(long)]
        confirm: bool,
        /// Run even when compat is broken/incompatible.
        #[arg(long)]
        force: bool,
        /// Record this run's output shape as the fixture (types only).
        #[arg(long)]
        write_fixture: bool,
    },
    /// Run a flow once; never retries an unknown or failed result.
    Run {
        /// JSON flow file, or a registry id such as `health/export-all`.
        target: String,
        /// Ephemeral flow input in KEY=VALUE form. Repeat for multiple inputs.
        /// Values are used for this run only and are never written to the flow.
        #[arg(long = "input", value_name = "KEY=VALUE")]
        inputs: Vec<String>,
        /// Required for flows declared `risk: side_effect` (send/publish/pay/delete).
        #[arg(long)]
        confirm: bool,
        /// Run even when compat is broken/incompatible for the installed app version.
        #[arg(long)]
        force: bool,
        /// Write a machine-readable record of this run into DIR (created 0700,
        /// files 0600). Structure only: typed input and screen text are never
        /// written. Checked for writability before anything is sent.
        #[arg(long = "artifacts-dir", value_name = "DIR")]
        artifacts_dir: Option<std::path::PathBuf>,
    },
    /// Show the app versions installed on the phone that compat is computed from.
    Apps {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Mirror the official flow registry into the local store (~/.iphone-use/flows).
    Update,
    /// List installed flows.
    List {
        /// Only flows in this category (e.g. health, system, finance, im).
        #[arg(long)]
        category: Option<String>,
        /// Only flows for this app directory (e.g. health) or bundle id.
        #[arg(long)]
        app: Option<String>,
        /// Only flows with at least one recorded hardware verification.
        #[arg(long)]
        verified: bool,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Show one flow's metadata, inputs, and step templates.
    Info {
        /// Registry id such as `health/export-all`, or a flow file.
        target: String,
    },
    /// Install a local flow file into the store under a registry id (survives `update`).
    Add {
        /// JSON flow file to install.
        file: PathBuf,
        /// Registry id to install it as, e.g. `myapp/daily-check`.
        #[arg(long = "as", value_name = "APP/FLOW")]
        id: String,
    },
    /// Remove an installed flow (an official flow returns on the next `update`).
    Remove {
        /// Registry id such as `myapp/daily-check`.
        id: String,
    },
    /// Show the official source, any override, and the local store path.
    Sources,
    /// Open a pull request adding a validated flow to the official registry (uses `gh`).
    Publish {
        /// Flow file, or an id installed with `flow add`.
        source: String,
        /// Registry id to publish as, e.g. `health/export-all-zh-cn`.
        #[arg(long = "as", value_name = "APP/FLOW")]
        id: String,
        /// Human app name; only used when the app is new to the registry.
        #[arg(long)]
        app_name: Option<String>,
        /// Foreground-app label per language (repeatable), e.g. --alias Health --alias 健康.
        #[arg(long = "alias", value_name = "LABEL")]
        aliases: Vec<String>,
        /// What you verified and where; goes into the PR body.
        #[arg(long)]
        note: Option<String>,
        /// Open as a draft PR.
        #[arg(long)]
        draft: bool,
    },
    /// File an issue on the official registry for a flow that failed (uses `gh`).
    Report {
        /// Registry id that failed.
        id: String,
        /// JSON result printed by the failing `flow run` (inline, or @path to a file).
        #[arg(long, value_name = "JSON|@FILE")]
        result: Option<String>,
        /// What you expected vs what the phone showed.
        #[arg(long)]
        note: Option<String>,
    },
}

fn main() -> anyhow::Result<()> {
    // While the process is still single-threaded (see `core::env`).
    iu_core::env::adopt_legacy_names();
    let cli = Cli::parse();
    // A stdio bridge mostly waits on pipes and HTTP. Do not allocate one
    // worker per CPU for every agent conversation. The shared HTTP listener
    // has bounded workers for its concurrent sessions.
    let mut runtime = if cli.listen.is_some() {
        let mut runtime = tokio::runtime::Builder::new_multi_thread();
        runtime.worker_threads(2);
        runtime
    } else {
        tokio::runtime::Builder::new_current_thread()
    };
    runtime.enable_all().build()?.block_on(run(cli))
}

/// Whether a command drives the phone (`Some(true)`), can use it when it is
/// there (`Some(false)`), or never contacts it. The MCP server resolves its
/// phone per call instead.
fn uses_phone(command: &Command) -> Option<bool> {
    match command {
        Command::Test { validate: true, .. } => None,
        Command::Flow { command } => match command {
            FlowCommand::Validate { .. } | FlowCommand::Update | FlowCommand::Info { .. } | FlowCommand::Add { .. }
            | FlowCommand::Remove { .. } | FlowCommand::Sources | FlowCommand::Publish { .. } => None,
            FlowCommand::List { .. } | FlowCommand::Report { .. } => Some(false),
            FlowCommand::Draft { .. } | FlowCommand::Run { .. } | FlowCommand::Verify { .. } | FlowCommand::Apps { .. } => Some(true),
        },
        Command::Test { .. } | Command::Schedule { .. } | Command::Jev { .. } => Some(true),
    }
}

/// `IPHONE_USE_INSTANCE=macmini/i13`: point this command at that phone on
/// another computer. Fails rather than fall back to a phone on this one.
async fn adopt_remote_instance(name: &str) -> anyhow::Result<()> {
    let store = hosts::load(&hosts::store_path()?)?;
    let phone = store.phone(name)
        .ok_or_else(|| anyhow::anyhow!("no phone named {name}; iphone-use hosts list shows the ones you added"))?;
    let url = hosts::reach(&phone.urls, phone.key.as_deref()).await
        .map_err(|why| anyhow::anyhow!("{name}: {why}"))?;
    std::env::set_var("IPHONE_USE_URL", url);
    std::env::set_var("IPHONE_USE_TOKEN", &phone.token);
    let owner = client::set_env("IPHONE_USE_OWNER").unwrap_or_else(|| format!("mcp-{}", std::process::id()));
    std::env::set_var("IPHONE_USE_OWNER", hosts::remote_owner(&owner));
    client::ADOPTED.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    // Log to stderr so it does not interfere with the MCP stdio protocol on
    // stdout/stdin.  MCP clients typically capture stderr for diagnostics.
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .init();
    let own_name = client::set_env("IPHONE_USE_OWNER").is_none();
    let mut adopted = false;
    if let (Some(name), Some(needed)) = (client::default_remote(client::set_env), cli.command.as_ref().and_then(uses_phone)) {
        match adopt_remote_instance(&name).await {
            Err(error) if needed => return Err(error),
            result => adopted = result.is_ok(),
        }
    }
    let result = dispatch(cli).await;
    if adopted && own_name {
        // The other daemon cannot see this process end, as a local one does.
        server::release_if_owned(&client::DaemonClient::from_env()).await;
    }
    result
}

async fn dispatch(cli: Cli) -> anyhow::Result<()> {
    if let Some(Command::Jev { command: JevCommand::Run { goal, app, max_steps } }) = &cli.command {
        let report = jev::run(
            &client::DaemonClient::from_env(),
            jev::Options { goal: goal.clone(), app: app.clone(), max_steps: *max_steps },
        )
        .await?;
        println!("{}", serde_json::to_string_pretty(&report)?);
        if report["ok"] != true {
            anyhow::bail!("jev stopped with status {}", report["status"]);
        }
        return Ok(());
    }
    if let Some(Command::Test { suite, json, junit, confirm, artifacts_dir, owner, validate, from, retries }) = &cli.command {
        if let Some(owner) = owner {
            std::env::set_var("IPHONE_USE_OWNER", owner);
        }
        let code = suite::test_command(
            suite,
            suite::TestOptions {
                json: *json,
                junit: junit.clone(),
                confirm: *confirm,
                artifacts_dir: artifacts_dir.clone(),
                validate_only: *validate,
                from: from.clone(),
                retries: *retries,
            },
        )
        .await;
        std::process::exit(code);
    }
    if let Some(Command::Schedule { command }) = cli.command {
        let daemon = client::DaemonClient::from_env();
        return match command {
            ScheduleCommand::Add { cron, flow, test, inputs, confirm, name, webhook, window_mins, jitter_mins } => {
                schedule::add(
                    &daemon,
                    schedule::AddOptions { cron, flow, test, inputs, confirm, name, webhook, window_mins, jitter_mins },
                )
                .await
            }
            ScheduleCommand::Update { id, jitter_mins } => schedule::set_jitter(&daemon, &id, jitter_mins).await,
            ScheduleCommand::List { json } => schedule::list(&daemon, json).await,
            ScheduleCommand::Runs { id, json } => schedule::runs(&daemon, id.as_deref(), json).await,
            ScheduleCommand::Run { id } => schedule::run_now(&daemon, &id).await,
            ScheduleCommand::Disable { id } => schedule::set_enabled(&daemon, &id, false).await,
            ScheduleCommand::Enable { id } => schedule::set_enabled(&daemon, &id, true).await,
            ScheduleCommand::Rm { id } => schedule::remove(&daemon, &id).await,
        };
    }
    if let Some(Command::Flow { command }) = cli.command {
        return match command {
            FlowCommand::Validate { target } => flow::validate_command(&target),
            FlowCommand::Draft { out } => {
                let response = client::DaemonClient::from_env().flow_draft().await?;
                let Some(mut draft) = response.json.clone().filter(|_| response.status.is_success())
                else {
                    anyhow::bail!("no draft: {}", response.body());
                };
                if let Some(path) = out {
                    draft["validation"] = flow::save_draft(&path, &draft["flow"])?;
                    draft["saved_as"] = serde_json::json!(path);
                }
                println!("{}", serde_json::to_string_pretty(&draft)?);
                Ok(())
            }
            FlowCommand::Run {
                target,
                inputs,
                confirm,
                force,
                artifacts_dir,
            } => {
                flow::run_command(
                    &target,
                    &inputs,
                    confirm,
                    force,
                    artifacts_dir.as_deref(),
                    None,
                )
                .await
            }
            FlowCommand::Verify {
                target,
                inputs,
                confirm,
                force,
                write_fixture,
            } => flow::run_command(&target, &inputs, confirm, force, None, Some(write_fixture)).await,
            FlowCommand::Apps { json } => {
                let daemon = client::DaemonClient::from_env();
                match compat::installed_apps(&daemon).await {
                    Some(apps) if json => println!("{}", serde_json::to_string_pretty(&apps)?),
                    Some(apps) => {
                        println!(
                            "{} · iOS {} · {} apps via {}",
                            apps.device.as_deref().unwrap_or("?"),
                            apps.ios.as_deref().unwrap_or("?"),
                            apps.apps.len(),
                            apps.source
                        );
                        for (bundle, app) in &apps.apps {
                            println!(
                                "{:<48} {:<12} {}{}",
                                bundle,
                                app.version.as_deref().unwrap_or("-"),
                                app.name.as_deref().unwrap_or(""),
                                if app.system { "  (system → iOS version)" } else { "" }
                            );
                        }
                    }
                    None => anyhow::bail!(
                        "installed app versions unknown: the daemon has no /agent/apps (issue #76) and it is not on loopback for the devicectl fallback"
                    ),
                }
                Ok(())
            }
            FlowCommand::Update => {
                let report = registry::update().await?;
                println!("{}", serde_json::to_string_pretty(&report)?);
                Ok(())
            }
            FlowCommand::List {
                category,
                app,
                verified,
                json,
            } => {
                let filter = registry::ListFilter {
                    category,
                    app,
                    verified_only: verified,
                };
                let (entries, index) = registry::list(&filter)?;
                let installed = compat::installed_apps(&client::DaemonClient::from_env()).await;
                if json {
                    println!(
                        "{}",
                        registry::list_json(&entries, &index, installed.as_ref())
                    );
                } else {
                    print!(
                        "{}",
                        registry::list_text(&entries, &index, installed.as_ref())
                    );
                }
                Ok(())
            }
            FlowCommand::Info { target } => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&registry::info(&target)?)?
                );
                Ok(())
            }
            FlowCommand::Add { file, id } => {
                println!("{}", registry::add(&file, &id)?);
                Ok(())
            }
            FlowCommand::Remove { id } => {
                println!("{}", registry::remove(&id)?);
                Ok(())
            }
            FlowCommand::Sources => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&registry::sources_json()?)?
                );
                Ok(())
            }
            FlowCommand::Publish {
                source,
                id,
                app_name,
                aliases,
                note,
                draft,
            } => {
                let path = contrib::publish_source(&source)?;
                let options = contrib::PublishOptions {
                    id,
                    app_name,
                    aliases,
                    note,
                    draft,
                };
                let report = tokio::task::spawn_blocking(move || contrib::publish(&path, &options))
                    .await??;
                println!("{}", serde_json::to_string_pretty(&report)?);
                Ok(())
            }
            FlowCommand::Report { id, result, note } => {
                let result = match result {
                    Some(text) if text.starts_with('@') => Some(serde_json::from_slice(
                        &std::fs::read(&text[1..])
                            .map_err(|e| anyhow::anyhow!("read {}: {e}", &text[1..]))?,
                    )?),
                    Some(text) => Some(serde_json::from_str(&text)?),
                    None => None,
                };
                if result.is_none() && note.as_deref().is_none_or(|n| n.trim().is_empty()) {
                    anyhow::bail!("pass --result (the failing `flow run` JSON) or --note");
                }
                let status = client::DaemonClient::from_env()
                    .status()
                    .await
                    .ok()
                    .and_then(|s| serde_json::to_value(s).ok());
                let context = contrib::ReportContext {
                    id,
                    result,
                    status,
                    application: None,
                    note,
                };
                let outcome =
                    tokio::task::spawn_blocking(move || contrib::report(&context)).await??;
                println!("{}", serde_json::to_string_pretty(&outcome)?);
                Ok(())
            }
        };
    }

    // Build the daemon client from env.
    let daemon = client::DaemonClient::from_env();
    tracing::info!(
        url = %daemon.base_url(),
        label = cli.label.as_deref().unwrap_or(""),
        "iphone-use-mcp starting"
    );

    // Refused before binding (and before the pre-warm), so a mistake never
    // opens the port or wakes the phone.
    let mcp_token = http::token_from_env();
    if let Some(addr) = &cli.listen {
        http::check_bind(addr, mcp_token.as_deref())?;
    }

    // Discovery and idle conversations must not wake a phone or contact the
    // daemon. Startup pre-warming is an explicit opt-in; tool calls still
    // use the existing readiness/reconnect path.
    if !std::env::var("IPHONE_USE_OBSERVER").is_ok_and(|v| v.trim() == "1")
        && std::env::var("IPHONE_USE_MCP_PREWARM").is_ok_and(|v| v.trim() == "1") {
        let daemon = daemon.clone();
        tokio::spawn(async move {
            match daemon.prewarm("session_start").await {
                Ok(body) => tracing::debug!(%body, "pre-warm"),
                Err(e) => tracing::debug!("pre-warm request failed: {e:#}"),
            }
        });
    }

    if let Some(addr) = cli.listen {
        let token = mcp_token;
        let listener = tokio::net::TcpListener::bind(addr).await?;
        tracing::info!(
            addr = %listener.local_addr()?,
            path = http::MCP_PATH,
            token = token.is_some(),
            "serving MCP over streamable HTTP"
        );
        let shutdown = async {
            let _ = tokio::signal::ctrl_c().await;
        };
        http::serve(listener, daemon, token, shutdown).await?;
        tracing::info!("iphone-use-mcp exiting");
        return Ok(());
    }

    // Run until the MCP client closes the pipe.
    let handler = server::PhoneHandler::new(daemon);
    let on_exit = handler.clone();
    let service = handler.serve(stdio()).await?;
    let served = service.waiting().await;
    on_exit.release_own_leases().await;
    served?;

    tracing::info!("iphone-use-mcp exiting");
    Ok(())
}
