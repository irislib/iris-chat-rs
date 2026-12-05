//! A single long-lived core owns the profile; all clients share that runtime.
use super::iris_message_rows::MessageRowWatcher;
use super::iris_nearby::{
    enable_requested_nearby_transports, nearby_stream_payload, nearby_summary_json,
    CliNativeNearby, NearbyCommands,
};
use super::iris_service_transport::{self as transport, Connection};
use super::*;
use interprocess::local_socket::{prelude::*, Stream};
use std::io::ErrorKind;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const ACTIVE_LOOP_SLEEP: Duration = Duration::from_millis(20);
const IDLE_LOOP_SLEEP: Duration = Duration::from_millis(100);

#[derive(Subcommand)]
pub(super) enum ServiceCommands {
    /// Keep this profile online and serve local commands until stopped.
    Run {
        #[arg(long)]
        nearby_lan: bool,
        #[arg(long)]
        nearby_bluetooth: bool,
    },
    /// Show service and message-server health.
    Status,
    /// Stop the service after any current command finishes.
    Stop,
}

pub(super) fn route(cli: &Cli) -> Result<bool> {
    if matches!(
        cli.command,
        Commands::Maintenance(MaintenanceTopCommands::Update(_))
    ) {
        return Ok(false);
    }
    let data_dir = cli.data_dir.clone().unwrap_or_else(default_data_dir);
    if let Commands::Maintenance(MaintenanceTopCommands::Service(ServiceCommands::Run {
        nearby_lan,
        nearby_bluetooth,
    })) = &cli.command
    {
        ensure_private_data_dir(&data_dir)?;
        serve(&data_dir.canonicalize()?, *nearby_lan, *nearby_bluetooth)?;
        return Ok(true);
    }
    let is_service = matches!(
        cli.command,
        Commands::Maintenance(MaintenanceTopCommands::Service(_))
    );
    let required = is_service || std::env::var_os("IRIS_REQUIRE_SERVICE").is_some_and(|v| v == "1");
    if !data_dir.exists() {
        anyhow::ensure!(!required, "Iris service is not running for this profile");
        return Ok(false);
    }
    let data_dir = data_dir.canonicalize()?;
    let stream = match Stream::connect(transport::name(&data_dir)?) {
        Ok(s) => s,
        Err(e)
            if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused)
                && !required =>
        {
            return Ok(false)
        }
        Err(e) => return Err(e).context("Cannot connect to Iris service"),
    };
    transport::verify_peer(&stream, &data_dir)?;
    let mut connection = Connection::new(stream)?;
    // Encode arguments, never shell text; the service parses the same CLI grammar.
    let args: Vec<String> = std::env::args().skip(1).collect();
    connection.queue(&json!({"version":1,"profile":data_dir,"args":args}))?;
    let mut last_frame = Instant::now();
    let mut idle_polls = 0_u32;
    loop {
        connection.flush()?;
        anyhow::ensure!(
            last_frame.elapsed() < Duration::from_secs(300),
            "Iris service timed out; check delivery before retrying a send"
        );
        if let Some(frame) = connection.receive(32 * 1024 * 1024)? {
            last_frame = Instant::now();
            idle_polls = 0;
            match frame["type"].as_str() {
                Some("result") => {
                    print_output(cli.json, command_name(&cli.command), frame["data"].clone())?;
                    return Ok(true);
                }
                Some("error") => anyhow::bail!(
                    "{}",
                    frame["error"].as_str().unwrap_or("Service command failed")
                ),
                Some("stream") => print_stream_envelope(
                    frame["command"].as_str().unwrap_or("message"),
                    frame["data"].clone(),
                )?,
                Some("heartbeat") => (),
                _ => anyhow::bail!("Unsupported Iris service response"),
            }
            continue;
        }
        idle_polls = idle_polls.saturating_add(1);
        let delay = if idle_polls < 5 {
            Duration::from_millis(10)
        } else {
            Duration::from_millis(50)
        };
        thread::sleep(delay);
    }
}

enum SubscriptionKind {
    Messages {
        watcher: Box<MessageRowWatcher>,
        stream_nearby: bool,
        last_nearby_rev: u64,
    },
    Nearby {
        last_nearby_rev: u64,
    },
}

struct Subscription {
    kind: SubscriptionKind,
    interval: Duration,
    next_poll: Instant,
    next_heartbeat: Instant,
}
struct Client {
    connection: Connection,
    accepted: Instant,
    done: bool,
    subscription: Option<Subscription>,
}

fn serve(data_dir: &Path, nearby_lan: bool, nearby_bluetooth: bool) -> Result<()> {
    // Acquire the unchanged core lock BEFORE reclaiming a stale endpoint.
    let cli = CliApp::open(data_dir)?;
    let listener = transport::bind(data_dir)?;
    let native_nearby = Arc::new(CliNativeNearby::start(cli.app.clone()));
    cli.reconciler.attach_native_nearby(native_nearby.clone());
    cli.app.dispatch(AppAction::AppForegrounded);
    enable_requested_nearby_transports(&cli, nearby_lan, nearby_bluetooth)?;
    native_nearby.sync_from_state(&cli.app.state());
    print_stream_envelope("service", json!({"ready":true,"pid":std::process::id()}))?;
    let mut clients: Vec<Client> = Vec::new();
    let mut stopping = false;
    let result = (|| -> Result<()> {
        while !stopping || clients.iter().any(|c| c.done) {
            let mut active_work = false;
            if !stopping {
                for _ in 0..8 {
                    match listener.accept() {
                        Ok(stream) if clients.len() < 32 => {
                            if transport::verify_peer(&stream, data_dir).is_ok() {
                                clients.push(Client {
                                    connection: Connection::new(stream)?,
                                    accepted: Instant::now(),
                                    done: false,
                                    subscription: None,
                                });
                                active_work = true;
                            }
                        }
                        Ok(_) => (),
                        Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            clients.retain_mut(|client| {
                if client.subscription.is_none() {
                    active_work = true;
                }
                match poll_client(
                    client,
                    &cli,
                    data_dir,
                    nearby_lan,
                    nearby_bluetooth,
                    &native_nearby,
                    &mut stopping,
                ) {
                    Ok(keep) => keep,
                    Err(error) => {
                        // Drain errors through the same bounded nonblocking path as results.
                        // A diagnostic can exceed one socket/pipe write; dropping it here
                        // would hide the command outcome from the client.
                        if client.done {
                            return false;
                        }
                        if client
                            .connection
                            .queue(&json!({"type":"error","error":error.to_string()}))
                            .is_err()
                        {
                            return false;
                        }
                        client.done = true;
                        true
                    }
                }
            });
            // The reconciler retains updates for short commands; a daemon must
            // not retain every incoming event for its entire lifetime.
            if let Ok(mut updates) = cli.reconciler.updates.lock() {
                updates.clear();
            }
            thread::sleep(if active_work {
                ACTIVE_LOOP_SLEEP
            } else {
                IDLE_LOOP_SLEEP
            });
        }
        Ok(())
    })();
    // Close subscribers before releasing the profile guard.
    drop(clients);
    drop(listener);
    drop(native_nearby);
    cli.app.shutdown();
    result
}

fn poll_client(
    client: &mut Client,
    cli: &CliApp,
    data_dir: &Path,
    nearby_lan: bool,
    nearby_bluetooth: bool,
    native_nearby: &Arc<CliNativeNearby>,
    stopping: &mut bool,
) -> Result<bool> {
    if client.done {
        return Ok(!client.connection.flush()?);
    }
    if *stopping {
        return Ok(false);
    }
    if let Some(subscription) = &mut client.subscription {
        let now = Instant::now();
        if now >= subscription.next_poll {
            match &mut subscription.kind {
                SubscriptionKind::Messages {
                    watcher,
                    stream_nearby,
                    last_nearby_rev,
                } => {
                    let current_rev = cli.app.state().rev;
                    for message in watcher.poll(data_dir, current_rev)? {
                        client
                            .connection
                            .queue(&json!({"type":"stream","command":"message","data":message}))?;
                    }
                    if *stream_nearby {
                        let cached = cli.reconciler.nearby_snapshot(&cli.app);
                        if cached.revision != *last_nearby_rev {
                            *last_nearby_rev = cached.revision;
                            client.connection.queue(&json!({
                                "type": "stream",
                                "command": "nearby",
                                "data": nearby_stream_payload(&cached),
                            }))?;
                        }
                    }
                }
                SubscriptionKind::Nearby { last_nearby_rev } => {
                    let cached = cli.reconciler.nearby_snapshot(&cli.app);
                    if cached.revision != *last_nearby_rev {
                        *last_nearby_rev = cached.revision;
                        client.connection.queue(&json!({
                            "type": "stream",
                            "command": "nearby",
                            "data": nearby_stream_payload(&cached),
                        }))?;
                    }
                }
            }
            subscription.next_poll = now + subscription.interval;
        }
        if now >= subscription.next_heartbeat {
            client.connection.queue(&json!({"type":"heartbeat"}))?;
            subscription.next_heartbeat = now + HEARTBEAT_INTERVAL;
        }
        client.connection.flush()?;
        return Ok(true);
    }
    anyhow::ensure!(
        client.accepted.elapsed() < Duration::from_secs(5),
        "Service request timed out"
    );
    let Some(request) = client.connection.receive(1024 * 1024)? else {
        return Ok(true);
    };
    anyhow::ensure!(
        request["version"] == 1,
        "Unsupported Iris service protocol version"
    );
    let args: Vec<String> = serde_json::from_value(request["args"].clone())?;
    let parsed = Cli::try_parse_from(std::iter::once("iris".to_string()).chain(args))?;
    // Resolve the profile in the client, whose cwd and IRIS_DATA_DIR may differ.
    // Commands always execute against this already-open core, never the parsed path.
    let requested_dir: PathBuf = serde_json::from_value(request["profile"].clone())?;
    anyhow::ensure!(
        requested_dir == data_dir,
        "A service command cannot change profiles"
    );
    let response = match parsed.command {
        Commands::Maintenance(MaintenanceTopCommands::Service(ServiceCommands::Status)) => {
            let state = cli.app.state();
            let cached = cli.reconciler.nearby_snapshot(&cli.app);
            let support: Value = serde_json::from_str(&cli.app.export_support_bundle_json())?;
            json!({
                "running": true,
                "pid": std::process::id(),
                "account_loaded": state.account.is_some(),
                "network_ready": cli.network_runtime_ready(&state, false),
                "connected_servers": support.pointer("/relay_transport/connected_relay_count").cloned().unwrap_or(json!(0)),
                "nearby_lan": nearby_lan || (state.preferences.nearby_enabled && state.preferences.nearby_lan_enabled),
                "nearby_bluetooth": nearby_bluetooth || (state.preferences.nearby_enabled && state.preferences.nearby_bluetooth_enabled),
                "nearby": nearby_summary_json(&state, &cached),
            })
        }
        Commands::Maintenance(MaintenanceTopCommands::Service(ServiceCommands::Stop)) => {
            *stopping = true;
            json!({"stopping":true})
        }
        Commands::Maintenance(
            MaintenanceTopCommands::Service(ServiceCommands::Run { .. })
            | MaintenanceTopCommands::Update(_),
        ) => anyhow::bail!("Stop the existing service before starting or updating it"),
        Commands::Nearby(NearbyCommands::Watch {
            interval_ms,
            lan,
            bluetooth,
        }) => {
            if lan || bluetooth {
                enable_requested_nearby_transports(cli, lan, bluetooth)?;
                native_nearby.sync_from_state(&cli.app.state());
            }
            subscribe_nearby(client, cli, interval_ms)?;
            return Ok(true);
        }
        Commands::Messages(MessageTopCommands::Listen {
            chat,
            interval_ms,
            nearby_lan: requested_lan,
            nearby_bluetooth: requested_bt,
        }) => {
            if requested_lan || requested_bt {
                enable_requested_nearby_transports(cli, requested_lan, requested_bt)?;
                native_nearby.sync_from_state(&cli.app.state());
            }
            subscribe(
                client,
                cli,
                data_dir,
                chat.as_deref(),
                interval_ms,
                "listen",
                true,
                requested_lan || requested_bt || nearby_lan || nearby_bluetooth,
            )?;
            return Ok(true);
        }
        Commands::Messages(MessageTopCommands::Tail {
            follow: true,
            chat,
            interval_ms,
            ..
        }) => {
            subscribe(
                client,
                cli,
                data_dir,
                chat.as_deref(),
                interval_ms,
                "tail",
                true,
                false,
            )?;
            return Ok(true);
        }
        Commands::Messages(MessageTopCommands::Tail { limit, chat, .. }) => {
            tail_messages(data_dir, limit, chat.as_deref())?
        }
        Commands::Messages(MessageTopCommands::Search { query, limit }) => {
            search_messages(data_dir, &query, limit)?
        }
        command => {
            let result = handle_command(cli, data_dir, command)?;
            native_nearby.sync_from_state(&cli.app.state());
            result
        }
    };
    client
        .connection
        .queue(&json!({"type":"result","data":response}))?;
    client.done = true;
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn subscribe(
    client: &mut Client,
    cli: &CliApp,
    data_dir: &Path,
    chat: Option<&str>,
    interval_ms: u64,
    command: &str,
    network: bool,
    stream_nearby: bool,
) -> Result<()> {
    let state = cli.app.state();
    let owner = require_account(&state)?.public_key_hex;
    let chat = normalize_chat_filter(&state, chat);
    let watcher = MessageRowWatcher::open(data_dir, chat.clone(), owner, state.rev)?;
    client.connection.queue(&json!({"type":"stream","command":command,"data":{"ready":true,"chat":chat,"network":network}}))?;
    let mut last_nearby_rev = 0;
    if stream_nearby {
        let initial = cli.reconciler.nearby_snapshot(&cli.app);
        last_nearby_rev = initial.revision;
        client.connection.queue(&json!({
            "type": "stream",
            "command": "nearby",
            "data": nearby_stream_payload(&initial),
        }))?;
    }
    let now = Instant::now();
    client.subscription = Some(Subscription {
        kind: SubscriptionKind::Messages {
            watcher: Box::new(watcher),
            stream_nearby,
            last_nearby_rev,
        },
        interval: Duration::from_millis(interval_ms.clamp(100, 60_000)),
        next_poll: now,
        next_heartbeat: now + HEARTBEAT_INTERVAL,
    });
    Ok(())
}

fn subscribe_nearby(client: &mut Client, cli: &CliApp, interval_ms: u64) -> Result<()> {
    let initial = cli.reconciler.nearby_snapshot(&cli.app);
    let last_nearby_rev = initial.revision;
    client.connection.queue(&json!({
        "type": "stream",
        "command": "nearby",
        "data": nearby_stream_payload(&initial),
    }))?;
    let now = Instant::now();
    client.subscription = Some(Subscription {
        kind: SubscriptionKind::Nearby { last_nearby_rev },
        interval: Duration::from_millis(interval_ms.clamp(100, 60_000)),
        next_poll: now,
        next_heartbeat: now + HEARTBEAT_INTERVAL,
    });
    Ok(())
}
