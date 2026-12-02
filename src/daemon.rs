use crate::config::{pid_path, runtime_dir, socket_path, Channel, Config};
use crate::ipc::{is_daemon_running, DaemonStatus, Request, Response, RouteRuleInfo};
use crate::pipewire::{
    dump_graph, restore_stream_stereo, route_stream_to_channel, AudioGraph, AudioSink,
};
use crate::url_player::{spawn_url_player, ManagedUrlPlayer};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct DaemonState {
    config: Config,
    /// Active application routing rules: normalized app query -> (display query, Channel).
    app_rules: HashMap<String, (String, Channel)>,
    /// Optional fallback channel for all other audio streams not matched by explicit rules.
    auto_channel: Option<Channel>,
    /// Stream IDs that splitaudio has routed (so `-D` can restore them to stereo).
    routed_stream_ids: HashSet<u32>,
    /// Active URL playback processes managed by splitaudio.
    url_players: Vec<ManagedUrlPlayer>,
}

pub fn run_daemon() -> Result<(), String> {
    if is_daemon_running() {
        eprintln!("splitaudio background manager is already running.");
        return Ok(());
    }

    let dir = runtime_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create runtime dir {}: {e}", dir.display()))?;

    let sock = socket_path();
    if sock.exists() {
        let _ = fs::remove_file(&sock);
    }

    let listener = UnixListener::bind(&sock)
        .map_err(|e| format!("Failed to bind daemon socket {}: {e}", sock.display()))?;
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Failed to set socket non-blocking: {e}"))?;

    let pid_file = pid_path();
    let _ = fs::write(&pid_file, format!("{}\n", std::process::id()));

    let config = Config::load().unwrap_or_default();
    let state = Arc::new(Mutex::new(DaemonState {
        config,
        ..Default::default()
    }));
    let running = Arc::new(AtomicBool::new(true));

    let (notify_tx, notify_rx) = mpsc::channel::<()>();

    // Spawn PipeWire monitor thread (`pw-dump -m`), recovering automatically if PipeWire restarts.
    let monitor_running = Arc::clone(&running);
    let monitor_tx = notify_tx.clone();
    thread::spawn(move || run_pw_monitor(monitor_running, monitor_tx));

    // Spawn IPC listener loop on a dedicated thread.
    let ipc_running = Arc::clone(&running);
    let ipc_state = Arc::clone(&state);
    let ipc_tx = notify_tx.clone();
    thread::spawn(move || {
        while ipc_running.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let st = Arc::clone(&ipc_state);
                    let r = Arc::clone(&ipc_running);
                    let tx = ipc_tx.clone();
                    thread::spawn(move || handle_client(stream, st, r, tx));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    eprintln!("[splitaudio] IPC accept error: {e}");
                    thread::sleep(Duration::from_millis(200));
                }
            }
        }
    });

    eprintln!(
        "[splitaudio] Background manager started (pid={})",
        std::process::id()
    );

    // Main reconciliation loop: reacts to PipeWire graph changes and periodic checks.
    while running.load(Ordering::Relaxed) {
        let _ = notify_rx.recv_timeout(Duration::from_millis(1200));
        // Brief debounce so rapid WirePlumber link bursts settle before reconciling.
        thread::sleep(Duration::from_millis(80));
        while notify_rx.try_recv().is_ok() {}

        if !running.load(Ordering::Relaxed) {
            break;
        }
        reconcile(&state);
    }

    let _ = fs::remove_file(&sock);
    let _ = fs::remove_file(&pid_file);
    eprintln!("[splitaudio] Background manager stopped cleanly.");
    Ok(())
}

fn run_pw_monitor(running: Arc<AtomicBool>, tx: mpsc::Sender<()>) {
    while running.load(Ordering::Relaxed) {
        let mut child = match Command::new("pw-dump")
            .arg("-m")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[splitaudio] pw-dump -m failed to start: {e}");
                thread::sleep(Duration::from_secs(2));
                continue;
            }
        };

        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if !running.load(Ordering::Relaxed) {
                    break;
                }
                match line {
                    Ok(l) => {
                        // Each pw-dump -m update ends with a top-level `]` line.
                        if l == "]" {
                            let _ = tx.send(());
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        let _ = child.kill();
        let _ = child.wait();
        if running.load(Ordering::Relaxed) {
            eprintln!("[splitaudio] PipeWire monitor disconnected; retrying in 1s...");
            thread::sleep(Duration::from_secs(1));
            let _ = tx.send(());
        }
    }
}

fn handle_client(
    mut stream: UnixStream,
    state: Arc<Mutex<DaemonState>>,
    running: Arc<AtomicBool>,
    notify_tx: mpsc::Sender<()>,
) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }

    let resp = match serde_json::from_str::<Request>(&line) {
        Ok(req) => process_request(req, &state, &running, &notify_tx),
        Err(e) => Response::Error {
            message: format!("Invalid request: {e}"),
        },
    };

    if let Ok(json) = serde_json::to_string(&resp) {
        let _ = stream.write_all(json.as_bytes());
        let _ = stream.write_all(b"\n");
        let _ = stream.flush();
    }
}

fn process_request(
    req: Request,
    state: &Arc<Mutex<DaemonState>>,
    running: &Arc<AtomicBool>,
    notify_tx: &mpsc::Sender<()>,
) -> Response {
    match req {
        Request::Ping => Response::Ok {
            message: "pong".to_string(),
        },
        Request::ReloadConfig => {
            match Config::load() {
                Ok(cfg) => {
                    if let Ok(mut st) = state.lock() {
                        st.config = cfg;
                    }
                    let _ = notify_tx.send(());
                    Response::Ok {
                        message: "Configuration reloaded.".to_string(),
                    }
                }
                Err(e) => Response::Error { message: e },
            }
        }
        Request::RouteApp { app, channel } => handle_route_app(state, &app, channel),
        Request::PlayUrl { url, channel } => handle_play_url(state, &url, channel),
        Request::SetAuto { channel } => handle_set_auto(state, channel),
        Request::Reset => handle_reset(state),
        Request::Status => handle_status(state),
        Request::Stop => {
            let _ = handle_reset(state);
            running.store(false, Ordering::Relaxed);
            let _ = notify_tx.send(());
            Response::Ok {
                message: "Manager stopped.".to_string(),
            }
        }
    }
}

fn resolve_selected_sink<'a>(
    config: &Config,
    graph: &'a AudioGraph,
) -> Result<&'a AudioSink, String> {
    let saved = config.selected_device.as_ref().ok_or_else(|| {
        "No output device selected. Run `splitaudio device` and `splitaudio use \"<device>\"` first."
            .to_string()
    })?;

    graph.find_saved_sink(saved).ok_or_else(|| {
        format!(
            "Selected output device '{}' ({}) is currently disconnected or unavailable.",
            saved.description, saved.node_name
        )
    })
}

fn handle_route_app(
    state: &Arc<Mutex<DaemonState>>,
    app: &str,
    channel: Channel,
) -> Response {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => return Response::Error { message: e },
    };

    let graph = match dump_graph() {
        Ok(g) => g,
        Err(e) => return Response::Error { message: e },
    };

    let sink = match resolve_selected_sink(&config, &graph) {
        Ok(s) => s,
        Err(e) => return Response::Error { message: e },
    };

    let streams = graph.find_streams_for_app(app);
    if streams.is_empty() {
        return Response::Error {
            message: format!(
                "No active audio stream detected for '{app}'. Make sure '{app}' is open and currently playing audio, then try again."
            ),
        };
    }

    let mut routed_ids = Vec::new();
    for stream in &streams {
        if let Err(e) = route_stream_to_channel(&graph, stream, sink, channel) {
            return Response::Error { message: e };
        }
        routed_ids.push(stream.id);
    }

    if let Ok(mut st) = state.lock() {
        st.config = config;
        st.app_rules
            .insert(app.trim().to_lowercase(), (app.trim().to_string(), channel));
        for id in routed_ids {
            st.routed_stream_ids.insert(id);
        }
    }

    Response::Ok {
        message: format!(
            "Routed '{app}' to {} on '{}'.",
            channel.as_str().to_uppercase(),
            sink.display_name()
        ),
    }
}

fn handle_play_url(
    state: &Arc<Mutex<DaemonState>>,
    url: &str,
    channel: Channel,
) -> Response {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => return Response::Error { message: e },
    };

    let graph = match dump_graph() {
        Ok(g) => g,
        Err(e) => return Response::Error { message: e },
    };

    let sink = match resolve_selected_sink(&config, &graph) {
        Ok(s) => s,
        Err(e) => return Response::Error { message: e },
    };

    if !sink.is_stereo() {
        return Response::Error {
            message: format!(
                "Device '{}' does not expose stereo FL/FR channels.",
                sink.display_name()
            ),
        };
    }

    let mut player = match spawn_url_player(url, channel) {
        Ok(p) => p,
        Err(e) => return Response::Error { message: e },
    };

    // Wait until the player creates an actual PipeWire stream (or fails).
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = player.child.try_wait() {
            let mut err_msg = String::new();
            if let Some(mut stderr) = player.child.stderr.take() {
                let _ = stderr.read_to_string(&mut err_msg);
            }
            return Response::Error {
                message: format!(
                    "URL playback exited early (status {status}) for '{url}': {}",
                    err_msg.trim()
                ),
            };
        }

        if let Ok(g) = dump_graph() {
            if let Some(live_sink) = g.find_saved_sink(config.selected_device.as_ref().unwrap()) {
                let streams = g.find_streams_for_pid(player.pid);
                if !streams.is_empty() {
                    for s in &streams {
                        if let Err(e) = route_stream_to_channel(&g, s, live_sink, channel) {
                            let _ = player.child.kill();
                            let _ = player.child.wait();
                            return Response::Error { message: e };
                        }
                    }
                    if let Ok(mut st) = state.lock() {
                        st.config = config;
                        for s in streams {
                            st.routed_stream_ids.insert(s.id);
                        }
                        st.url_players.push(player);
                    }
                    return Response::Ok {
                        message: format!(
                            "Playing URL on {} of '{}'.",
                            channel.as_str().to_uppercase(),
                            sink.display_name()
                        ),
                    };
                }
            }
        }
        thread::sleep(Duration::from_millis(150));
    }

    let _ = player.child.kill();
    let _ = player.child.wait();
    Response::Error {
        message: format!(
            "Timed out waiting for audio stream from '{url}'. Playback was aborted."
        ),
    }
}

fn explicit_stream_ids(graph: &AudioGraph, state: &DaemonState) -> HashSet<u32> {
    let mut ids = HashSet::new();
    for (app, _) in state.app_rules.values() {
        for s in graph.find_streams_for_app(app) {
            ids.insert(s.id);
        }
    }
    for p in &state.url_players {
        for s in graph.find_streams_for_pid(p.pid) {
            ids.insert(s.id);
        }
    }
    ids
}

fn handle_set_auto(state: &Arc<Mutex<DaemonState>>, channel: Channel) -> Response {
    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => return Response::Error { message: e },
    };

    let graph = match dump_graph() {
        Ok(g) => g,
        Err(e) => return Response::Error { message: e },
    };

    let sink = match resolve_selected_sink(&config, &graph) {
        Ok(s) => s,
        Err(e) => return Response::Error { message: e },
    };

    if !sink.is_stereo() {
        return Response::Error {
            message: format!(
                "Device '{}' does not expose stereo FL/FR channels.",
                sink.display_name()
            ),
        };
    }

    let explicit_ids = {
        let Ok(st) = state.lock() else {
            return Response::Error {
                message: "Internal lock error.".to_string(),
            };
        };
        explicit_stream_ids(&graph, &st)
    };

    let mut routed_ids = Vec::new();
    for stream in &graph.streams {
        if explicit_ids.contains(&stream.id) {
            continue;
        }
        if let Err(e) = route_stream_to_channel(&graph, stream, sink, channel) {
            return Response::Error { message: e };
        }
        routed_ids.push(stream.id);
    }

    if let Ok(mut st) = state.lock() {
        st.config = config;
        st.auto_channel = Some(channel);
        for id in &routed_ids {
            st.routed_stream_ids.insert(*id);
        }
    }

    Response::Ok {
        message: format!(
            "Auto-routing other streams to {} on '{}'.",
            channel.as_str().to_uppercase(),
            sink.display_name()
        ),
    }
}

fn handle_reset(state: &Arc<Mutex<DaemonState>>) -> Response {
    let mut restored_count = 0usize;
    let mut stopped_urls = 0usize;

    let (config, rules, stream_ids) = {
        let mut st = match state.lock() {
            Ok(s) => s,
            Err(e) => {
                return Response::Error {
                    message: format!("Internal lock error: {e}"),
                }
            }
        };
        for mut p in st.url_players.drain(..) {
            let _ = p.child.kill();
            let _ = p.child.wait();
            stopped_urls += 1;
        }
        let rules: Vec<String> = st.app_rules.keys().cloned().collect();
        let ids: HashSet<u32> = st.routed_stream_ids.drain().collect();
        st.app_rules.clear();
        st.auto_channel = None;
        (st.config.clone(), rules, ids)
    };

    if let Ok(graph) = dump_graph() {
        if let Some(saved) = &config.selected_device {
            if let Some(sink) = graph.find_saved_sink(saved) {
                let mut target_ids = stream_ids;
                for app in &rules {
                    for s in graph.find_streams_for_app(app) {
                        target_ids.insert(s.id);
                    }
                }
                for stream in &graph.streams {
                    if target_ids.contains(&stream.id)
                        && restore_stream_stereo(&graph, stream, sink).unwrap_or(false)
                    {
                        restored_count += 1;
                    }
                }
            }
        }
    }

    let _ = (restored_count, stopped_urls);
    Response::Ok {
        message: "Current device reset successfully.".to_string(),
    }
}

fn handle_status(state: &Arc<Mutex<DaemonState>>) -> Response {
    let graph = dump_graph().ok();
    let st = match state.lock() {
        Ok(s) => s,
        Err(e) => {
            return Response::Error {
                message: format!("Internal lock error: {e}"),
            }
        }
    };

    let selected_device = st
        .config
        .selected_device
        .as_ref()
        .map(|d| format!("{} ({})", d.description, d.node_name));

    let device_connected = match (&graph, &st.config.selected_device) {
        (Some(g), Some(saved)) => g.find_saved_sink(saved).is_some(),
        _ => false,
    };

    let mut rules = Vec::new();
    for (display, ch) in st.app_rules.values() {
        let active_streams = graph
            .as_ref()
            .map(|g| g.find_streams_for_app(display).len())
            .unwrap_or(0);
        rules.push(RouteRuleInfo {
            target: display.clone(),
            channel: *ch,
            active_streams,
            is_url: false,
        });
    }
    for p in &st.url_players {
        let active_streams = graph
            .as_ref()
            .map(|g| g.find_streams_for_pid(p.pid).len())
            .unwrap_or(0);
        rules.push(RouteRuleInfo {
            target: p.url.clone(),
            channel: p.channel,
            active_streams,
            is_url: true,
        });
    }
    if let Some(auto_ch) = st.auto_channel {
        let active_streams = graph
            .as_ref()
            .map(|g| {
                let explicit = explicit_stream_ids(g, &st);
                g.streams.iter().filter(|s| !explicit.contains(&s.id)).count()
            })
            .unwrap_or(0);
        rules.push(RouteRuleInfo {
            target: "auto (all other streams)".to_string(),
            channel: auto_ch,
            active_streams,
            is_url: false,
        });
    }

    Response::Status(DaemonStatus {
        pid: std::process::id(),
        selected_device,
        device_connected,
        rules,
    })
}

fn reconcile(state: &Arc<Mutex<DaemonState>>) {
    let (config, app_rules, url_pids, auto_channel) = {
        let mut st = match state.lock() {
            Ok(s) => s,
            Err(_) => return,
        };
        // Reap any finished URL players.
        st.url_players
            .retain_mut(|p| matches!(p.child.try_wait(), Ok(None)));

        if st.app_rules.is_empty() && st.url_players.is_empty() && st.auto_channel.is_none() {
            return;
        }
        let rules: Vec<(String, Channel)> = st
            .app_rules
            .values()
            .map(|(q, ch)| (q.clone(), *ch))
            .collect();
        let pids: Vec<(u32, Channel)> =
            st.url_players.iter().map(|p| (p.pid, p.channel)).collect();
        (st.config.clone(), rules, pids, st.auto_channel)
    };

    let Some(saved) = &config.selected_device else {
        return;
    };
    let Ok(graph) = dump_graph() else {
        return;
    };
    let Some(sink) = graph.find_saved_sink(saved) else {
        return;
    };
    if !sink.is_stereo() {
        return;
    }

    let mut newly_routed = Vec::new();
    let mut explicit_ids = HashSet::new();
    for (app, channel) in &app_rules {
        for stream in graph.find_streams_for_app(app) {
            explicit_ids.insert(stream.id);
            if route_stream_to_channel(&graph, stream, sink, *channel).is_ok() {
                newly_routed.push(stream.id);
            }
        }
    }
    for (pid, channel) in &url_pids {
        for stream in graph.find_streams_for_pid(*pid) {
            explicit_ids.insert(stream.id);
            if route_stream_to_channel(&graph, stream, sink, *channel).is_ok() {
                newly_routed.push(stream.id);
            }
        }
    }
    if let Some(auto_ch) = auto_channel {
        for stream in &graph.streams {
            if explicit_ids.contains(&stream.id) {
                continue;
            }
            if route_stream_to_channel(&graph, stream, sink, auto_ch).is_ok() {
                newly_routed.push(stream.id);
            }
        }
    }

    if !newly_routed.is_empty() {
        if let Ok(mut st) = state.lock() {
            for id in newly_routed {
                st.routed_stream_ids.insert(id);
            }
        }
    }
}

