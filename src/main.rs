mod config;
mod daemon;
mod ipc;
mod pipewire;
mod url_player;

use clap::{Parser, Subcommand};
use config::{Channel, Config, SavedDevice};
use ipc::{ensure_daemon_running, is_daemon_running, send_request, Request, Response};
use pipewire::{dump_graph, play_test_sound, set_sink_channel_volume};
use std::process::ExitCode;
use url_player::is_url;

#[derive(Parser, Debug)]
#[command(
    name = "splitaudio",
    version,
    about = "Route different Linux audio sources independently to the left or right channel via PipeWire",
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Route an application, stream ID/title, URL, or `auto` exclusively to the LEFT channel (or set LEFT volume with -v)
    #[arg(short = 'L', long = "left", value_name = "TARGET")]
    left: Option<String>,

    /// Route an application, stream ID/title, URL, or `auto` exclusively to the RIGHT channel (or set RIGHT volume with -v)
    #[arg(short = 'R', long = "right", value_name = "TARGET")]
    right: Option<String>,

    /// Set per-channel volume (0-100) when combined with -L and/or -R (e.g. `splitaudio -v -L 80`)
    #[arg(short = 'v', long = "volume")]
    volume: bool,

    /// Reset audio routing back to normal stereo (`splitaudio -D` or `splitaudio -D reset`)
    #[arg(short = 'D', long = "reset", num_args = 0..=1, default_missing_value = "reset", value_name = "reset")]
    reset: Option<String>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// List available audio output devices
    #[command(alias = "devices")]
    Device,
    /// Select an output device and play a short test sound
    Use {
        /// Device name, description, node name, or ID
        device: String,
    },
    /// Remove a saved output device selection
    Delete {
        /// Saved device name, description, or node name
        device: String,
    },
    /// List active audio streams (apps and browser tabs where exposed)
    #[command(alias = "streams")]
    List,
    /// Show selected device, background manager status, and active routes
    Status,
    /// Stop the background manager cleanly and restore stereo routing
    Stop,
    /// Run the background routing manager (started automatically as needed)
    #[command(hide = true)]
    Daemon,
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Some(Commands::Device) => cmd_device(),
        Some(Commands::Use { device }) => cmd_use(&device),
        Some(Commands::Delete { device }) => cmd_delete(&device),
        Some(Commands::List) => cmd_list(),
        Some(Commands::Status) => cmd_status(),
        Some(Commands::Stop) => cmd_stop(),
        Some(Commands::Daemon) => daemon::run_daemon(),
        None => handle_flags(cli.left, cli.right, cli.volume, cli.reset),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("Error: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_device() -> Result<(), String> {
    let graph = dump_graph()?;
    if graph.sinks.is_empty() {
        return Err("No audio output devices detected.".to_string());
    }

    let config = Config::load().unwrap_or_default();
    let selected_name = config.selected_device.as_ref().map(|d| d.node_name.as_str());

    println!("Available audio output devices:");
    for sink in &graph.sinks {
        let mut tags = Vec::new();
        if selected_name == Some(sink.node_name.as_str()) {
            tags.push("selected");
        }
        if sink.is_default {
            tags.push("system default");
        }
        if !sink.is_stereo() {
            tags.push("non-stereo");
        }
        let tag_str = if tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", tags.join(", "))
        };
        let channels = if sink.channels.is_empty() {
            "unknown".to_string()
        } else {
            sink.channels.join("/")
        };

        println!(
            "  [{}] {}{} \n      node: {}  channels: {}",
            sink.id,
            sink.display_name(),
            tag_str,
            sink.node_name,
            channels
        );
    }

    Ok(())
}

fn cmd_use(query: &str) -> Result<(), String> {
    let graph = dump_graph()?;
    let sink = graph.find_sink_by_query(query)?;

    if !sink.is_stereo() {
        return Err(format!(
            "Device '{}' ({}) does not expose stereo Left/Right (FL/FR) channels (detected: {:?}). \
             If this is a Bluetooth headset, switch its profile to A2DP stereo rather than mono HFP/HSP.",
            sink.display_name(),
            sink.node_name,
            sink.channels
        ));
    }

    let mut config = Config::load().unwrap_or_default();
    config.selected_device = Some(SavedDevice {
        node_name: sink.node_name.clone(),
        description: sink.display_name().to_string(),
    });
    config.save()?;

    play_test_sound(sink)?;

    if is_daemon_running() {
        let _ = send_request(&Request::ReloadConfig);
    }

    println!("Selected '{}'.", sink.display_name());
    Ok(())
}

fn cmd_delete(query: &str) -> Result<(), String> {
    let mut config = Config::load()?;
    let Some(saved) = config.selected_device.clone() else {
        return Err("No saved output device to delete.".to_string());
    };

    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Err("Device name cannot be empty.".to_string());
    }

    let matches = saved.node_name.to_lowercase() == q
        || saved.description.to_lowercase() == q
        || saved.description.to_lowercase().contains(&q)
        || saved.node_name.to_lowercase().contains(&q);

    if !matches {
        return Err(format!(
            "Saved device is '{}' ({}), which does not match '{query}'.",
            saved.description, saved.node_name
        ));
    }

    if is_daemon_running() {
        let _ = send_request(&Request::Reset);
    }

    config.selected_device = None;
    config.save()?;

    if is_daemon_running() {
        let _ = send_request(&Request::ReloadConfig);
    }

    println!("Removed '{}'.", saved.description);
    Ok(())
}

fn cmd_list() -> Result<(), String> {
    let graph = dump_graph()?;
    if graph.streams.is_empty() {
        println!("No active audio streams.");
        return Ok(());
    }

    for s in &graph.streams {
        let title = if s.media_name.is_empty() {
            String::new()
        } else {
            format!(" - {}", s.media_name)
        };
        println!("[{}] {}{}", s.id, s.display_name(), title);
    }
    Ok(())
}

fn parse_volume_pct(raw: &str) -> Result<u8, String> {
    let trimmed = raw.trim().trim_end_matches('%');
    let val: u16 = trimmed
        .parse()
        .map_err(|_| format!("Invalid volume '{raw}'. Expected a percentage from 0 to 100."))?;
    if val > 100 {
        return Err(format!("Volume '{val}%' exceeds maximum of 100%."));
    }
    Ok(val as u8)
}

fn handle_flags(
    left: Option<String>,
    right: Option<String>,
    volume: bool,
    reset: Option<String>,
) -> Result<(), String> {
    if let Some(arg) = reset {
        if left.is_some() || right.is_some() || volume {
            return Err("Cannot combine -D (--reset) with -L, -R, or -v.".to_string());
        }
        if !arg.eq_ignore_ascii_case("reset") {
            return Err(format!("Unknown argument '{arg}' for -D. Use `splitaudio -D reset` or `splitaudio -D`."));
        }
        return cmd_reset();
    }

    if volume {
        if left.is_none() && right.is_none() {
            return Err("Specify -L <0-100> and/or -R <0-100> with -v (e.g. `splitaudio -v -L 80`).".to_string());
        }
        let l_vol = left.as_deref().map(parse_volume_pct).transpose()?;
        let r_vol = right.as_deref().map(parse_volume_pct).transpose()?;
        return cmd_volume(l_vol, r_vol);
    }

    let mut had_error = false;
    if let Some(target) = left {
        if let Err(e) = cmd_route(&target, Channel::Left) {
            eprintln!("Error: {e}");
            had_error = true;
        }
    }
    if let Some(target) = right {
        if let Err(e) = cmd_route(&target, Channel::Right) {
            eprintln!("Error: {e}");
            had_error = true;
        }
    }

    if had_error {
        std::process::exit(1);
    }
    Ok(())
}

fn cmd_volume(left: Option<u8>, right: Option<u8>) -> Result<(), String> {
    let config = Config::load()?;
    let saved = config.selected_device.as_ref().ok_or_else(|| {
        "No output device selected. Run `splitaudio device` and `splitaudio use \"<device>\"` first."
            .to_string()
    })?;

    let graph = dump_graph()?;
    let sink = graph.find_saved_sink(saved).ok_or_else(|| {
        format!(
            "Selected output device '{}' ({}) is currently disconnected or unavailable.",
            saved.description, saved.node_name
        )
    })?;

    let (new_l, new_r) = set_sink_channel_volume(sink, left, right)?;
    println!("Volume on '{}': LEFT {}%, RIGHT {}%.", sink.display_name(), new_l, new_r);
    Ok(())
}

fn cmd_route(target: &str, channel: Channel) -> Result<(), String> {
    let config = Config::load()?;
    if config.selected_device.is_none() {
        return Err(
            "No output device selected. Run `splitaudio device` and `splitaudio use \"<device>\"` first."
                .to_string(),
        );
    }

    ensure_daemon_running()?;

    let req = if target.eq_ignore_ascii_case("auto") {
        Request::SetAuto { channel }
    } else if is_url(target) {
        Request::PlayUrl {
            url: target.to_string(),
            channel,
        }
    } else {
        Request::RouteApp {
            app: target.to_string(),
            channel,
        }
    };

    match send_request(&req)? {
        Response::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        Response::Error { message } => Err(message),
        Response::Status(_) => Err("Unexpected status response from manager.".to_string()),
    }
}

fn cmd_reset() -> Result<(), String> {
    if !is_daemon_running() {
        println!("Current device reset successfully.");
        return Ok(());
    }

    match send_request(&Request::Reset)? {
        Response::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        Response::Error { message } => Err(message),
        Response::Status(_) => Err("Unexpected response from manager.".to_string()),
    }
}

fn cmd_status() -> Result<(), String> {
    let config = Config::load().unwrap_or_default();
    if !is_daemon_running() {
        println!("Background manager: stopped");
        match config.selected_device {
            Some(d) => println!("Selected device:    {} ({})", d.description, d.node_name),
            None => println!("Selected device:    (none)"),
        }
        println!("Active routes:      (none)");
        return Ok(());
    }

    match send_request(&Request::Status)? {
        Response::Status(st) => {
            println!("Background manager: running (pid={})", st.pid);
            match st.selected_device {
                Some(dev) => {
                    let conn = if st.device_connected {
                        "connected"
                    } else {
                        "disconnected"
                    };
                    println!("Selected device:    {dev} [{conn}]");
                }
                None => println!("Selected device:    (none)"),
            }
            if st.rules.is_empty() {
                println!("Active routes:      (none)");
            } else {
                println!("Active routes:");
                for r in st.rules {
                    let kind = if r.is_url { "url" } else { "app" };
                    println!(
                        "  - [{}] {} -> {} ({} active stream(s))",
                        kind,
                        r.target,
                        r.channel.as_str().to_uppercase(),
                        r.active_streams
                    );
                }
            }
            Ok(())
        }
        Response::Error { message } => Err(message),
        Response::Ok { message } => {
            println!("{message}");
            Ok(())
        }
    }
}

fn cmd_stop() -> Result<(), String> {
    if !is_daemon_running() {
        println!("Manager is not running.");
        return Ok(());
    }

    match send_request(&Request::Stop)? {
        Response::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        Response::Error { message } => Err(message),
        Response::Status(_) => Err("Unexpected response from manager.".to_string()),
    }
}

