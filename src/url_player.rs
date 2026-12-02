use crate::config::Channel;
use std::process::{Child, Command, Stdio};

#[derive(Debug)]
pub struct ManagedUrlPlayer {
    pub url: String,
    pub channel: Channel,
    pub child: Child,
    pub pid: u32,
}

pub fn is_url(input: &str) -> bool {
    let lower = input.trim().to_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn command_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Starts a background audio-only player for `url` and returns the spawned child process.
/// Does NOT claim playback succeeded yet; the caller must wait for its PipeWire stream to appear.
pub fn spawn_url_player(url: &str, channel: Channel) -> Result<ManagedUrlPlayer, String> {
    let trimmed = url.trim();
    if !is_url(trimmed) {
        return Err(format!(
            "Unsupported URL '{trimmed}'. Only http:// and https:// URLs are supported."
        ));
    }

    if command_exists("mpv") {
        let child = Command::new("mpv")
            .arg("--no-video")
            .arg("--no-terminal")
            .arg("--force-window=no")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start mpv: {e}"))?;
        let pid = child.id();
        return Ok(ManagedUrlPlayer {
            url: trimmed.to_string(),
            channel,
            child,
            pid,
        });
    }

    let has_ffplay = command_exists("ffplay");
    let has_ytdlp = command_exists("yt-dlp");

    if has_ytdlp && has_ffplay {
        let resolve = Command::new("yt-dlp")
            .arg("-f")
            .arg("bestaudio/best")
            .arg("-g")
            .arg("--no-playlist")
            .arg(trimmed)
            .output()
            .map_err(|e| format!("Failed to run yt-dlp: {e}"))?;

        if !resolve.status.success() {
            let err = String::from_utf8_lossy(&resolve.stderr);
            return Err(format!(
                "yt-dlp could not resolve audio stream for '{trimmed}': {}",
                err.trim()
            ));
        }

        let stream_url = String::from_utf8_lossy(&resolve.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .to_string();

        if stream_url.is_empty() {
            return Err(format!(
                "yt-dlp returned an empty stream URL for '{trimmed}'."
            ));
        }

        let child = Command::new("ffplay")
            .arg("-nodisp")
            .arg("-autoexit")
            .arg("-loglevel")
            .arg("error")
            .arg(&stream_url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start ffplay: {e}"))?;
        let pid = child.id();
        return Ok(ManagedUrlPlayer {
            url: trimmed.to_string(),
            channel,
            child,
            pid,
        });
    }

    if has_ffplay {
        let child = Command::new("ffplay")
            .arg("-nodisp")
            .arg("-autoexit")
            .arg("-loglevel")
            .arg("error")
            .arg(trimmed)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("Failed to start ffplay: {e}"))?;
        let pid = child.id();
        return Ok(ManagedUrlPlayer {
            url: trimmed.to_string(),
            channel,
            child,
            pid,
        });
    }

    Err(
        "URL playback requires 'mpv' (recommended) or 'yt-dlp' + 'ffplay' (ffmpeg).\n\
         Install on Fedora with: sudo dnf install mpv yt-dlp\n\
         Or: sudo dnf install ffmpeg && pip install yt-dlp"
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_detection() {
        assert!(is_url("https://youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(is_url("http://example.com/stream.mp3"));
        assert!(!is_url("spotify"));
        assert!(!is_url("vlc"));
    }
}

