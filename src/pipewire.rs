use crate::config::{runtime_dir, Channel, SavedDevice};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<Output, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("Failed to spawn command: {e}"))?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf);
        }
        buf
    });

    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut err) = stderr_pipe {
            let _ = err.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_handle.join().unwrap_or_default();
                let stderr = stderr_handle.join().unwrap_or_default();
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = stdout_handle.join();
                    let _ = stderr_handle.join();
                    return Err("PipeWire command timed out".to_string());
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("Failed waiting for command: {e}"));
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioSink {
    pub id: u32,
    pub node_name: String,
    pub description: String,
    pub nick: Option<String>,
    pub in_fl: Option<u32>,
    pub in_fr: Option<u32>,
    pub channels: Vec<String>,
    pub is_default: bool,
}

impl AudioSink {
    pub fn is_stereo(&self) -> bool {
        self.in_fl.is_some() && self.in_fr.is_some()
    }

    pub fn display_name(&self) -> &str {
        if !self.description.is_empty() {
            &self.description
        } else if let Some(nick) = &self.nick {
            if !nick.is_empty() {
                return nick;
            }
            &self.node_name
        } else {
            &self.node_name
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamPort {
    pub id: u32,
    pub channel: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AudioStream {
    pub id: u32,
    pub node_name: String,
    pub app_name: String,
    pub binary: String,
    pub media_name: String,
    pub pid: Option<u32>,
    pub out_ports: Vec<StreamPort>,
}

impl AudioStream {
    pub fn display_name(&self) -> &str {
        if !self.app_name.is_empty() {
            &self.app_name
        } else if !self.binary.is_empty() {
            &self.binary
        } else {
            &self.node_name
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioLink {
    pub id: u32,
    pub output_node_id: u32,
    pub output_port_id: u32,
    pub input_port_id: u32,
}

#[derive(Debug, Clone)]
pub struct AudioGraph {
    pub sinks: Vec<AudioSink>,
    pub streams: Vec<AudioStream>,
    pub links: Vec<AudioLink>,
}

/// Checks that PipeWire CLI tools are installed and the PipeWire daemon is reachable.
pub fn dump_graph() -> Result<AudioGraph, String> {
    let output = run_with_timeout(Command::new("pw-dump"), Duration::from_secs(4)).map_err(|e| {
        if e.contains("No such file") || e.contains("not found") {
            "pw-dump not found. Please install PipeWire utilities (e.g. `sudo dnf install pipewire-utils`).".to_string()
        } else {
            format!("Failed to execute pw-dump: {e}")
        }
    })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "PipeWire is not running or not reachable ({}). Ensure the PipeWire user service is active.",
            stderr.trim()
        ));
    }

    let json_str = String::from_utf8(output.stdout)
        .map_err(|e| format!("Invalid UTF-8 from pw-dump: {e}"))?;
    parse_pw_dump(&json_str)
}

pub fn parse_pw_dump(json_str: &str) -> Result<AudioGraph, String> {
    let objects: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| format!("Failed to parse pw-dump JSON: {e}"))?;
    parse_pw_objects(&objects)
}

pub fn parse_pw_objects(objects: &[Value]) -> Result<AudioGraph, String> {
    let mut default_sink_name: Option<String> = None;
    let mut sink_nodes: Vec<(u32, String, String, Option<String>)> = Vec::new();
    let mut stream_nodes: Vec<(u32, String, String, String, String, Option<u32>, Option<u32>)> =
        Vec::new();
    let mut client_pids: HashMap<u32, u32> = HashMap::new();
    let mut ports_by_node: HashMap<u32, Vec<(u32, String, Option<String>, String)>> = HashMap::new();
    let mut links: Vec<AudioLink> = Vec::new();

    for obj in objects {
        let Some(id) = obj.get("id").and_then(|v| v.as_u64()).map(|v| v as u32) else {
            continue;
        };
        let obj_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

        match obj_type {
            "PipeWire:Interface:Client" => {
                if let Some(pid) = obj
                    .pointer("/info/props/application.process.id")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()))
                    .map(|v| v as u32)
                {
                    client_pids.insert(id, pid);
                }
            }
            "PipeWire:Interface:Metadata" => {
                let meta_name = obj
                    .pointer("/props/metadata.name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if meta_name == "default" {
                    if let Some(entries) = obj.get("metadata").and_then(|v| v.as_array()) {
                        let mut configured: Option<String> = None;
                        for entry in entries {
                            let key = entry.get("key").and_then(|v| v.as_str()).unwrap_or("");
                            let name = entry
                                .pointer("/value/name")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            if key == "default.audio.sink" {
                                default_sink_name = name;
                            } else if key == "default.configured.audio.sink" && configured.is_none()
                            {
                                configured = name;
                            }
                        }
                        if default_sink_name.is_none() {
                            default_sink_name = configured;
                        }
                    }
                }
            }
            "PipeWire:Interface:Node" => {
                let Some(props) = obj.pointer("/info/props") else {
                    continue;
                };
                let media_class = props
                    .get("media.class")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let node_name = props
                    .get("node.name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();

                if media_class == "Audio/Sink" {
                    let description = props
                        .get("node.description")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&node_name)
                        .to_string();
                    let nick = props
                        .get("node.nick")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    sink_nodes.push((id, node_name, description, nick));
                } else if media_class == "Stream/Output/Audio" {
                    let app_name = props
                        .get("application.name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let binary = props
                        .get("application.process.binary")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let media_name = props
                        .get("media.name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let pid = props
                        .get("application.process.id")
                        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()))
                        .map(|v| v as u32);
                    let client_id = props
                        .get("client.id")
                        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()))
                        .map(|v| v as u32);
                    stream_nodes.push((id, node_name, app_name, binary, media_name, pid, client_id));
                }
            }
            "PipeWire:Interface:Port" => {
                let Some(props) = obj.pointer("/info/props") else {
                    continue;
                };
                let Some(node_id) = props
                    .get("node.id")
                    .and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse::<u64>().ok()))
                    .map(|v| v as u32)
                else {
                    continue;
                };
                let direction = props
                    .get("port.direction")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let channel = props
                    .get("audio.channel")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let port_name = props
                    .get("port.name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                ports_by_node
                    .entry(node_id)
                    .or_default()
                    .push((id, direction, channel, port_name));
            }
            "PipeWire:Interface:Link" => {
                let Some(info) = obj.get("info") else {
                    continue;
                };
                let out_node = info
                    .get("output-node-id")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                let out_port = info
                    .get("output-port-id")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                let in_port = info
                    .get("input-port-id")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32);
                if let (Some(on), Some(op), Some(ip)) = (out_node, out_port, in_port) {
                    links.push(AudioLink {
                        id,
                        output_node_id: on,
                        output_port_id: op,
                        input_port_id: ip,
                    });
                }
            }
            _ => {}
        }
    }

    let sinks = sink_nodes
        .into_iter()
        .map(|(id, node_name, description, nick)| {
            let ports = ports_by_node.get(&id).map(|v| v.as_slice()).unwrap_or(&[]);
            let mut in_fl = None;
            let mut in_fr = None;
            let mut channels = Vec::new();
            for (port_id, dir, channel, port_name) in ports {
                if dir != "in" {
                    continue;
                }
                let ch = channel.clone().unwrap_or_else(|| {
                    if port_name.ends_with("_FL") || port_name == "FL" {
                        "FL".to_string()
                    } else if port_name.ends_with("_FR") || port_name == "FR" {
                        "FR".to_string()
                    } else {
                        port_name.clone()
                    }
                });
                if ch == "FL" && in_fl.is_none() {
                    in_fl = Some(*port_id);
                } else if ch == "FR" && in_fr.is_none() {
                    in_fr = Some(*port_id);
                }
                channels.push(ch);
            }
            let is_default = default_sink_name.as_deref() == Some(node_name.as_str());
            AudioSink {
                id,
                node_name,
                description,
                nick,
                in_fl,
                in_fr,
                channels,
                is_default,
            }
        })
        .collect();

    let streams = stream_nodes
        .into_iter()
        .map(|(id, node_name, app_name, binary, media_name, pid, client_id)| {
            let resolved_pid = pid.or_else(|| client_id.and_then(|cid| client_pids.get(&cid).copied()));
            let ports = ports_by_node.get(&id).map(|v| v.as_slice()).unwrap_or(&[]);
            let out_ports = ports
                .iter()
                .filter(|(_, dir, _, _)| dir == "out")
                .map(|(port_id, _, channel, _)| StreamPort {
                    id: *port_id,
                    channel: channel.clone(),
                })
                .collect();
            AudioStream {
                id,
                node_name,
                app_name,
                binary,
                media_name,
                pid: resolved_pid,
                out_ports,
            }
        })
        .collect();

    Ok(AudioGraph {
        sinks,
        streams,
        links,
    })
}

impl AudioGraph {
    /// Finds a sink matching a saved device preference.
    pub fn find_saved_sink(&self, saved: &SavedDevice) -> Option<&AudioSink> {
        self.sinks
            .iter()
            .find(|s| s.node_name == saved.node_name)
            .or_else(|| {
                self.sinks
                    .iter()
                    .find(|s| s.description.eq_ignore_ascii_case(&saved.description))
            })
    }

    /// Finds a sink matching a user query (ID, exact name/description, or unambiguous substring).
    pub fn find_sink_by_query(&self, query: &str) -> Result<&AudioSink, String> {
        let q = query.trim();
        if q.is_empty() {
            return Err("Device name cannot be empty.".to_string());
        }
        if self.sinks.is_empty() {
            return Err("No audio output devices detected.".to_string());
        }

        if let Ok(id) = q.parse::<u32>() {
            if let Some(sink) = self.sinks.iter().find(|s| s.id == id) {
                return Ok(sink);
            }
        }

        if let Some(sink) = self.sinks.iter().find(|s| s.node_name == q) {
            return Ok(sink);
        }

        let q_lower = q.to_lowercase();
        let exact: Vec<&AudioSink> = self
            .sinks
            .iter()
            .filter(|s| {
                s.description.to_lowercase() == q_lower
                    || s.nick.as_deref().unwrap_or("").to_lowercase() == q_lower
                    || s.node_name.to_lowercase() == q_lower
            })
            .collect();
        if exact.len() == 1 {
            return Ok(exact[0]);
        }

        let partial: Vec<&AudioSink> = self
            .sinks
            .iter()
            .filter(|s| {
                s.description.to_lowercase().contains(&q_lower)
                    || s.nick
                        .as_deref()
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q_lower)
                    || s.node_name.to_lowercase().contains(&q_lower)
            })
            .collect();

        match partial.len() {
            0 => {
                let available: Vec<String> = self
                    .sinks
                    .iter()
                    .map(|s| format!("  - {} ({})", s.display_name(), s.node_name))
                    .collect();
                Err(format!(
                    "Output device '{q}' not found or not connected.\nAvailable output devices:\n{}",
                    available.join("\n")
                ))
            }
            1 => Ok(partial[0]),
            _ => {
                let matches: Vec<String> = partial
                    .iter()
                    .map(|s| format!("  - {} ({})", s.display_name(), s.node_name))
                    .collect();
                Err(format!(
                    "Device query '{q}' matched multiple output devices:\n{}\nPlease specify a more exact name or node name.",
                    matches.join("\n")
                ))
            }
        }
    }

    /// Finds all active audio streams matching an application query, stream ID, or media title.
    pub fn find_streams_for_app(&self, query: &str) -> Vec<&AudioStream> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        if let Ok(id) = trimmed.parse::<u32>() {
            let by_id: Vec<&AudioStream> = self.streams.iter().filter(|s| s.id == id).collect();
            if !by_id.is_empty() {
                return by_id;
            }
        }
        let q = trimmed.to_lowercase();
        let aliases = app_aliases(&q);

        self.streams
            .iter()
            .filter(|s| stream_matches(s, &q, &aliases))
            .collect()
    }

    /// Finds active audio streams owned by a specific PID.
    pub fn find_streams_for_pid(&self, pid: u32) -> Vec<&AudioStream> {
        self.streams.iter().filter(|s| s.pid == Some(pid)).collect()
    }
}

fn app_aliases(q: &str) -> Vec<&'static str> {
    match q {
        "chrome" | "google-chrome" | "google chrome" => {
            vec!["google chrome", "google-chrome", "chrome"]
        }
        "chromium" | "chromium-browser" => vec!["chromium", "chromium-browser"],
        "brave" | "brave-browser" => vec!["brave", "brave-browser"],
        "firefox" => vec!["firefox"],
        "spotify" => vec!["spotify"],
        "vlc" => vec!["vlc", "vlc media player"],
        _ => Vec::new(),
    }
}

fn stream_matches(stream: &AudioStream, q_lower: &str, aliases: &[&str]) -> bool {
    let fields = [
        stream.binary.to_lowercase(),
        stream.app_name.to_lowercase(),
        stream.node_name.to_lowercase(),
        stream.media_name.to_lowercase(),
    ];

    for field in &fields {
        if field.is_empty() {
            continue;
        }
        if field == q_lower || field.contains(q_lower) {
            return true;
        }
        for alias in aliases {
            if field == alias || field.contains(alias) {
                return true;
            }
        }
    }
    false
}

/// Routes a single stream exclusively to `channel` (Left or Right) on `sink`.
/// Returns `true` if any links were modified.
pub fn route_stream_to_channel(
    graph: &AudioGraph,
    stream: &AudioStream,
    sink: &AudioSink,
    channel: Channel,
) -> Result<bool, String> {
    if !sink.is_stereo() {
        return Err(format!(
            "Device '{}' does not expose stereo FL/FR channels (detected channels: {:?}). If this is a Bluetooth device, ensure it is using a stereo A2DP profile rather than a mono headset profile.",
            sink.display_name(),
            sink.channels
        ));
    }
    if stream.out_ports.is_empty() {
        return Ok(false);
    }

    let target_port = match channel {
        Channel::Left => sink.in_fl.unwrap(),
        Channel::Right => sink.in_fr.unwrap(),
    };

    let desired: HashSet<(u32, u32)> = stream
        .out_ports
        .iter()
        .map(|p| (p.id, target_port))
        .collect();

    reconcile_stream_links(graph, stream.id, &desired)
}

/// Restores normal stereo links for a stream onto `sink`.
pub fn restore_stream_stereo(
    graph: &AudioGraph,
    stream: &AudioStream,
    sink: &AudioSink,
) -> Result<bool, String> {
    if !sink.is_stereo() || stream.out_ports.is_empty() {
        return Ok(false);
    }

    let fl = sink.in_fl.unwrap();
    let fr = sink.in_fr.unwrap();
    let mut desired: HashSet<(u32, u32)> = HashSet::new();

    for (idx, port) in stream.out_ports.iter().enumerate() {
        match port.channel.as_deref() {
            Some("FL") => {
                desired.insert((port.id, fl));
            }
            Some("FR") => {
                desired.insert((port.id, fr));
            }
            Some("MONO") => {
                desired.insert((port.id, fl));
                desired.insert((port.id, fr));
            }
            _ => {
                if idx % 2 == 0 {
                    desired.insert((port.id, fl));
                } else {
                    desired.insert((port.id, fr));
                }
            }
        }
    }

    reconcile_stream_links(graph, stream.id, &desired)
}

fn compute_link_diff(
    graph: &AudioGraph,
    stream_id: u32,
    desired: &HashSet<(u32, u32)>,
) -> (Vec<u32>, Vec<(u32, u32)>) {
    let mut to_remove = Vec::new();
    let mut existing_pairs: HashSet<(u32, u32)> = HashSet::new();

    for link in &graph.links {
        if link.output_node_id != stream_id {
            continue;
        }
        let pair = (link.output_port_id, link.input_port_id);
        if !desired.contains(&pair) {
            to_remove.push(link.id);
        } else {
            existing_pairs.insert(pair);
        }
    }

    let to_create: Vec<(u32, u32)> = desired
        .iter()
        .copied()
        .filter(|pair| !existing_pairs.contains(pair))
        .collect();

    (to_remove, to_create)
}

fn reconcile_stream_links(
    graph: &AudioGraph,
    stream_id: u32,
    desired: &HashSet<(u32, u32)>,
) -> Result<bool, String> {
    let (to_remove, to_create) = compute_link_diff(graph, stream_id, desired);
    let changed = !to_remove.is_empty() || !to_create.is_empty();

    for link_id in to_remove {
        destroy_link(link_id)?;
    }
    for (out_port, in_port) in to_create {
        create_link(out_port, in_port)?;
    }

    Ok(changed)
}

fn create_link(out_port_id: u32, in_port_id: u32) -> Result<(), String> {
    let mut cmd = Command::new("pw-link");
    cmd.arg(out_port_id.to_string()).arg(in_port_id.to_string());
    match run_with_timeout(cmd, Duration::from_millis(450)) {
        Ok(out) => {
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stderr.contains("File exists") {
                    return Err(format!(
                        "pw-link {} -> {} failed: {}",
                        out_port_id,
                        in_port_id,
                        stderr.trim()
                    ));
                }
            }
            Ok(())
        }
        Err(_) => {
            // `pw-link` can stay waiting for a paused/corked stream's link to become ACTIVE
            // even after the link has already been created in the PipeWire graph.
            if let Ok(graph) = dump_graph() {
                if graph
                    .links
                    .iter()
                    .any(|l| l.output_port_id == out_port_id && l.input_port_id == in_port_id)
                {
                    return Ok(());
                }
            }
            Err(format!(
                "Timed out creating PipeWire link {} -> {}.",
                out_port_id, in_port_id
            ))
        }
    }
}

fn destroy_link(link_id: u32) -> Result<(), String> {
    let mut cmd = Command::new("pw-link");
    cmd.arg("-d").arg(link_id.to_string());
    let out = run_with_timeout(cmd, Duration::from_secs(3))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Link may have already disappeared if stream closed concurrently.
        if !stderr.contains("not found") && !stderr.contains("No such file") {
            return Err(format!("pw-link -d {} failed: {}", link_id, stderr.trim()));
        }
    }
    Ok(())
}

/// Plays a short stereo test chime directly to `sink.node_name` without changing the system default sink.
pub fn play_test_sound(sink: &AudioSink) -> Result<(), String> {
    let dir = runtime_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create runtime dir {}: {e}", dir.display()))?;
    let wav_path = dir.join("test-chime.wav");
    let wav_bytes = generate_test_wav();
    fs::write(&wav_path, &wav_bytes)
        .map_err(|e| format!("Failed to write test sound {}: {e}", wav_path.display()))?;

    let pw_res = Command::new("pw-play")
        .arg("--target")
        .arg(&sink.node_name)
        .arg(&wav_path)
        .output();

    let _ = match pw_res {
        Ok(out) if out.status.success() => return Ok(()),
        Ok(out) => String::from_utf8_lossy(&out.stderr).to_string(),
        Err(e) => e.to_string(),
    };

    // Fallback to paplay if pw-play is unavailable
    let pa_res = Command::new("paplay")
        .arg(format!("--device={}", sink.node_name))
        .arg(&wav_path)
        .output()
        .map_err(|e| format!("Failed to play test sound with pw-play or paplay: {e}"))?;

    if pa_res.status.success() {
        Ok(())
    } else {
        Err(format!(
            "Failed to play test sound on '{}': {}",
            sink.display_name(),
            String::from_utf8_lossy(&pa_res.stderr).trim()
        ))
    }
}

/// Reads the current Left and Right channel volume percentages (0..=100+) of a sink via `pactl`.
pub fn get_sink_volumes(sink: &AudioSink) -> Result<(u8, u8), String> {
    let mut cmd = Command::new("pactl");
    cmd.arg("get-sink-volume").arg(&sink.node_name);
    let out = run_with_timeout(cmd, Duration::from_secs(3))?;
    if !out.status.success() {
        return Err(format!(
            "Failed to read volume for '{}': {}",
            sink.display_name(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_pactl_volumes(&text)
}

pub fn parse_pactl_volumes(text: &str) -> Result<(u8, u8), String> {
    let mut left = None;
    let mut right = None;
    for part in text.split(',') {
        let lower = part.to_lowercase();
        let pct = part
            .split('/')
            .nth(1)
            .and_then(|s| s.trim().strip_suffix('%'))
            .and_then(|s| s.trim().parse::<u16>().ok())
            .map(|v| v.min(100) as u8);
        if lower.contains("front-left") {
            left = pct;
        } else if lower.contains("front-right") {
            right = pct;
        }
    }
    match (left, right) {
        (Some(l), Some(r)) => Ok((l, r)),
        _ => Err(format!("Could not parse Left/Right volume from pactl output: {}", text.trim())),
    }
}

/// Sets Left and/or Right channel volume (0..=100) independently on `sink`.
pub fn set_sink_channel_volume(
    sink: &AudioSink,
    left: Option<u8>,
    right: Option<u8>,
) -> Result<(u8, u8), String> {
    if !sink.is_stereo() {
        return Err(format!(
            "Device '{}' does not expose stereo Left/Right channels.",
            sink.display_name()
        ));
    }
    let (cur_l, cur_r) = get_sink_volumes(sink)?;
    let new_l = left.unwrap_or(cur_l).min(100);
    let new_r = right.unwrap_or(cur_r).min(100);

    let mut cmd = Command::new("pactl");
    cmd.arg("set-sink-volume")
        .arg(&sink.node_name)
        .arg(format!("{new_l}%"))
        .arg(format!("{new_r}%"));
    let out = run_with_timeout(cmd, Duration::from_secs(3))?;
    if !out.status.success() {
        return Err(format!(
            "Failed to set volume on '{}': {}",
            sink.display_name(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok((new_l, new_r))
}

/// Generates a short (~0.4s) 44.1kHz 16-bit stereo PCM WAV chime (C5 -> E5).
fn generate_test_wav() -> Vec<u8> {
    let sample_rate: u32 = 44_100;
    let duration_samples: usize = (sample_rate as usize * 4) / 10; // 0.4s
    let num_channels: u16 = 2;
    let bits_per_sample: u16 = 16;
    let data_size: u32 = (duration_samples * num_channels as usize * 2) as u32;

    let mut buf = Vec::with_capacity(44 + data_size as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_size).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&num_channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * num_channels as u32 * (bits_per_sample / 8) as u32;
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    let block_align = num_channels * (bits_per_sample / 8);
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits_per_sample.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());

    let half = duration_samples / 2;
    let fade = 800usize;
    for i in 0..duration_samples {
        let freq = if i < half { 523.25_f64 } else { 659.25_f64 };
        let t = i as f64 / sample_rate as f64;
        let local_i = if i < half { i } else { i - half };
        let local_len = half;
        let env = if local_i < fade {
            local_i as f64 / fade as f64
        } else if local_i + fade > local_len {
            (local_len - local_i) as f64 / fade as f64
        } else {
            1.0
        };
        let sample = (f64::sin(2.0 * std::f64::consts::PI * freq * t) * env * 0.25 * 32767.0) as i16;
        let bytes = sample.to_le_bytes();
        buf.extend_from_slice(&bytes); // L
        buf.extend_from_slice(&bytes); // R
    }
    buf
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DUMP: &str = r#"[
      {
        "id": 1,
        "type": "PipeWire:Interface:Metadata",
        "props": { "metadata.name": "default" },
        "metadata": [
          { "key": "default.audio.sink", "value": { "name": "alsa_output.pci-0000.analog-stereo" } }
        ]
      },
      {
        "id": 40,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Sink",
            "node.name": "alsa_output.pci-0000.analog-stereo",
            "node.description": "Built-in Audio Analog Stereo"
          }
        }
      },
      {
        "id": 41,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 40, "port.direction": "in", "audio.channel": "FL", "port.name": "playback_FL" } }
      },
      {
        "id": 42,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 40, "port.direction": "in", "audio.channel": "FR", "port.name": "playback_FR" } }
      },
      {
        "id": 50,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Audio/Sink",
            "node.name": "bluez_output.11_22_33_44_55_66.1",
            "node.description": "JBL TUNE520BT",
            "node.nick": "JBL TUNE520BT"
          }
        }
      },
      {
        "id": 51,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 50, "port.direction": "in", "audio.channel": "FL", "port.name": "playback_FL" } }
      },
      {
        "id": 52,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 50, "port.direction": "in", "audio.channel": "FR", "port.name": "playback_FR" } }
      },
      {
        "id": 70,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Stream/Output/Audio",
            "node.name": "spotify",
            "application.name": "Spotify",
            "application.process.binary": "spotify",
            "application.process.id": 1234
          }
        }
      },
      {
        "id": 71,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 70, "port.direction": "out", "audio.channel": "FL", "port.name": "output_FL" } }
      },
      {
        "id": 72,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 70, "port.direction": "out", "audio.channel": "FR", "port.name": "output_FR" } }
      },
      {
        "id": 80,
        "type": "PipeWire:Interface:Node",
        "info": {
          "props": {
            "media.class": "Stream/Output/Audio",
            "node.name": "WEBRTC VoiceEngine",
            "application.name": "Google Chrome",
            "application.process.binary": "chrome",
            "application.process.id": 5678
          }
        }
      },
      {
        "id": 81,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 80, "port.direction": "out", "audio.channel": "FL", "port.name": "output_FL" } }
      },
      {
        "id": 82,
        "type": "PipeWire:Interface:Port",
        "info": { "props": { "node.id": 80, "port.direction": "out", "audio.channel": "FR", "port.name": "output_FR" } }
      }
    ]"#;

    #[test]
    fn parse_graph_and_match_devices_and_apps() {
        let graph = parse_pw_dump(SAMPLE_DUMP).expect("parse sample dump");
        assert_eq!(graph.sinks.len(), 2);
        assert!(graph.sinks[0].is_default);
        assert!(!graph.sinks[1].is_default);
        assert!(graph.sinks[1].is_stereo());

        let jbl = graph.find_sink_by_query("JBL TUNE520BT").expect("find JBL");
        assert_eq!(jbl.id, 50);
        assert_eq!(jbl.in_fl, Some(51));
        assert_eq!(jbl.in_fr, Some(52));

        let spotify = graph.find_streams_for_app("spotify");
        assert_eq!(spotify.len(), 1);
        assert_eq!(spotify[0].id, 70);

        let chrome = graph.find_streams_for_app("chrome");
        assert_eq!(chrome.len(), 1);
        assert_eq!(chrome[0].id, 80);
    }

    #[test]
    fn test_wav_header_is_valid() {
        let wav = generate_test_wav();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert!(wav.len() > 44);
    }

    #[test]
    fn link_diff_routes_exclusively_without_duplicates() {
        let mut graph = parse_pw_dump(SAMPLE_DUMP).expect("parse sample dump");
        // Simulate WirePlumber default stereo links: Spotify (71->41, 72->42) on built-in sink
        graph.links.push(AudioLink {
            id: 901,
            output_node_id: 70,
            output_port_id: 71,
            input_port_id: 41,
        });
        graph.links.push(AudioLink {
            id: 902,
            output_node_id: 70,
            output_port_id: 72,
            input_port_id: 42,
        });

        // Route Spotify to LEFT of JBL (in_fl = 51)
        let desired_left: HashSet<(u32, u32)> = [(71, 51), (72, 51)].into_iter().collect();
        let (to_remove, mut to_create) = compute_link_diff(&graph, 70, &desired_left);
        to_create.sort();
        assert_eq!(to_remove, vec![901, 902]);
        assert_eq!(to_create, vec![(71, 51), (72, 51)]);

        // If already routed, diff is empty (no duplicate links)
        graph.links = vec![
            AudioLink {
                id: 903,
                output_node_id: 70,
                output_port_id: 71,
                input_port_id: 51,
            },
            AudioLink {
                id: 904,
                output_node_id: 70,
                output_port_id: 72,
                input_port_id: 51,
            },
        ];
        let (to_remove2, to_create2) = compute_link_diff(&graph, 70, &desired_left);
        assert!(to_remove2.is_empty());
        assert!(to_create2.is_empty());
    }

    #[test]
    fn resolves_pid_from_client_object_when_missing_on_node() {
        let json = r#"[
          {
            "id": 97,
            "type": "PipeWire:Interface:Client",
            "info": { "props": { "application.process.id": 94379 } }
          },
          {
            "id": 102,
            "type": "PipeWire:Interface:Node",
            "info": {
              "props": {
                "media.class": "Stream/Output/Audio",
                "node.name": "ffplay",
                "application.name": "ffplay",
                "client.id": 97
              }
            }
          }
        ]"#;
        let graph = parse_pw_dump(json).expect("parse client fallback");
        let streams = graph.find_streams_for_pid(94379);
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].id, 102);
    }

    #[test]
    fn parses_pactl_left_right_volumes() {
        let sample = "Volume: front-left: 26216 /  40% / -23.87 dB,   front-right: 52428 /  80% / -5.81 dB\n        balance 0.50\n";
        let (l, r) = parse_pactl_volumes(sample).expect("parse pactl");
        assert_eq!((l, r), (40, 80));
    }
}

