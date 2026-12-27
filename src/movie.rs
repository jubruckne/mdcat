//! Local MP4 playback. FFmpeg paces both tracks, while the terminal consumes
//! only the latest complete frame so slow output cannot build up a backlog.
use std::{
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};

use crossterm::event::KeyCode;
use image::{DynamicImage, RgbImage};
use ratatui::{layout::Rect, widgets::Paragraph, Frame};
use ratatui_image::{
    picker::{Capability, Picker, ProtocolType},
    protocol::{halfblocks::Halfblocks, kitty::Kitty, sixel::Sixel, Protocol},
    Image,
};

pub fn matches(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
}

fn input(tool: &str) -> Command {
    let mut cmd = Command::new(tool);
    cmd.stdin(Stdio::null()).stderr(Stdio::null()).args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-f",
        "mov",
    ]);
    cmd
}

fn probe(path: &Path) -> (Option<f64>, bool) {
    let info = input("ffprobe")
        .args([
            "-show_entries",
            "format=duration:stream=codec_type",
            "-of",
            "json",
            "-i",
        ])
        .arg(path)
        .output()
        .ok()
        .and_then(|out| serde_json::from_slice::<serde_json::Value>(&out.stdout).ok());
    let Some(info) = info else {
        return (None, false);
    };
    let duration = info["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse().ok());
    let audio = info["streams"]
        .as_array()
        .is_some_and(|tracks| tracks.iter().any(|t| t["codec_type"] == "audio"));
    (duration, audio)
}

#[derive(Default)]
struct Output {
    latest: Option<(u64, RgbImage)>,
    done: bool,
}

struct Decoder {
    child: Child,
    output: Arc<Mutex<Output>>,
    start: f64,
    fps: u32,
    audio: bool,
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Decoder {
    fn start(
        path: &Path,
        (w, h): (u32, u32),
        start: f64,
        fps: u32,
        audio: bool,
    ) -> std::io::Result<Self> {
        let mut cmd = input("ffmpeg");
        let filter = format!(
            "fps={fps}:round=up,scale={w}:{h}:force_original_aspect_ratio=decrease:flags=bilinear,\
             format=rgb24,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2"
        );
        cmd.args(["-nostdin", "-threads", "1", "-ss"])
            .arg(start.to_string())
            .args(["-re", "-readrate_initial_burst", "0.01", "-i"])
            .arg(path)
            .args(["-map", "0:V:0", "-vf", &filter])
            .args(["-threads", "1", "-f", "rawvideo", "pipe:1"]);
        if audio {
            let device = if cfg!(target_os = "macos") {
                "audiotoolbox"
            } else {
                "pulse"
            };
            cmd.args([
                "-map", "0:a:0", "-ac", "2", "-ar", "48000", "-f", device, "default",
            ]);
        }
        let mut child = cmd.stdout(Stdio::piped()).spawn()?;
        let mut pipe = child.stdout.take().unwrap();
        let output = Arc::new(Mutex::new(Output::default()));
        let decoder = Self {
            child,
            output: output.clone(),
            start,
            fps,
            audio,
        };
        thread::Builder::new()
            .name("mp4 frames".into())
            .spawn(move || {
                for index in 0.. {
                    let mut image = RgbImage::new(w, h);
                    if pipe.read_exact(image.as_mut()).is_err() {
                        break;
                    }
                    output.lock().unwrap().latest = Some((index, image));
                }
                output.lock().unwrap().done = true;
            })?;
        Ok(decoder)
    }
}

pub struct Player {
    path: PathBuf,
    preview: bool,
    area: Rect,
    pixels: (u32, u32),
    duration: Option<f64>,
    has_audio: bool,
    muted: bool,
    decoder: Option<Decoder>,
    frame: Option<Protocol>,
    position: f64,
    paused: bool,
    ended: bool,
    error: Option<&'static str>,
    slot: u32,
}

impl Player {
    pub fn update(
        active: &mut Option<Self>,
        target: Option<(&Path, Rect, bool)>,
        picker: Option<&Picker>,
    ) {
        let (Some((path, pane, preview)), Some(picker)) = (target, picker) else {
            *active = None;
            return;
        };
        let area = Rect::new(
            pane.x + 2,
            pane.y + 1,
            pane.width.saturating_sub(4),
            pane.height.saturating_sub(2),
        );
        if area.is_empty() {
            *active = None;
            return;
        }
        if active
            .as_ref()
            .is_none_or(|p| p.path != path || p.preview != preview)
        {
            *active = None;
            let (duration, has_audio) = if preview { (None, false) } else { probe(path) };
            *active = Some(Self {
                path: path.into(),
                preview,
                area: Rect::default(),
                pixels: (0, 0),
                duration,
                has_audio,
                muted: preview,
                decoder: None,
                frame: None,
                position: 0.0,
                paused: false,
                ended: false,
                error: None,
                slot: 0,
            });
        }
        let player = active.as_mut().unwrap();
        if player.area != area {
            player.area = area;
            let font = picker.font_size();
            let (fw, fh) = if picker.protocol_type() == ProtocolType::Halfblocks {
                (1, 2)
            } else {
                (font.width, font.height)
            };
            let w = f64::from(area.width) * f64::from(fw);
            let h = f64::from(area.height) * f64::from(fh);
            let limit = if preview { 480.0 } else { 960.0 };
            let scale = (limit / w.max(h)).min(1.0);
            player.pixels = (
                (w * scale).round().max(2.) as u32,
                (h * scale).round().max(2.) as u32,
            );
            player.frame = None;
            player.restart();
        }
        player.poll(picker);
    }

    fn restart(&mut self) {
        self.decoder = None;
        self.error = None;
        let fps = if self.preview { 10 } else { 20 };
        match Decoder::start(
            &self.path,
            self.pixels,
            self.position,
            fps,
            self.has_audio && !self.muted && !self.paused && !self.ended,
        ) {
            Ok(decoder) => self.decoder = Some(decoder),
            Err(_) => self.error = Some("Cannot start ffmpeg. Install FFmpeg to play MP4 files."),
        }
    }

    fn poll(&mut self, picker: &Picker) {
        let Some(decoder) = &mut self.decoder else {
            return;
        };
        let (latest, done) = {
            let mut out = decoder.output.lock().unwrap();
            (out.latest.take(), out.done)
        };
        if let Some((index, image)) = latest {
            self.position = decoder.start + index as f64 / f64::from(decoder.fps);
            let image = DynamicImage::ImageRgb8(image);
            let size = self.area.as_size();
            self.slot ^= 1;
            // Reuse two Kitty IDs so long movies don't fill the terminal's image cache.
            let encoded = match picker.protocol_type() {
                ProtocolType::Kitty => Kitty::new(
                    image,
                    size,
                    0x4d5000 + self.slot,
                    picker.tmux_detected(),
                    false,
                    picker
                        .capabilities()
                        .contains(&Capability::KittySharedMemory),
                )
                .map(Protocol::Kitty),
                ProtocolType::Sixel => {
                    Sixel::new(image, size, picker.tmux_detected()).map(Protocol::Sixel)
                }
                _ => Halfblocks::new(image, size).map(Protocol::Halfblocks),
            };
            match encoded {
                Ok(frame) => self.frame = Some(frame),
                Err(_) => {
                    self.error = Some("Cannot display video frame.");
                    self.decoder = None;
                    return;
                }
            }
            if self.paused || self.ended {
                self.decoder = None;
                return;
            }
        }
        if done {
            let success = match decoder.child.try_wait() {
                Ok(None) => return,
                Ok(Some(status)) => status.success(),
                Err(_) => false,
            };
            // A missing audio backend should not prevent video playback.
            if !success && decoder.audio {
                self.has_audio = false;
                self.restart();
                return;
            }
            if !success || self.frame.is_none() {
                self.error = Some("Unable to decode MP4 video.");
            }
            self.decoder = None;
            self.ended = true;
        }
    }

    pub fn draw(&self, frame: &mut Frame<'_>) {
        if let Some(error) = self.error {
            frame.render_widget(Paragraph::new(error), self.area);
        } else if let Some(image) = &self.frame {
            frame.render_widget(Image::new(image), self.area);
        } else {
            frame.render_widget(Paragraph::new("Loading video…"), self.area);
        }
    }

    pub fn playing(&self) -> bool {
        self.decoder.is_some()
    }

    pub fn suspend(&mut self) {
        self.decoder = None;
    }

    pub fn resume(&mut self) {
        if !self.paused && !self.ended && self.error.is_none() {
            self.restart();
        }
    }

    pub fn key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char(' ') if !self.ended => {
                self.paused = !self.paused;
                if self.paused {
                    self.suspend();
                    return;
                }
            }
            KeyCode::Char(' ' | 'r') | KeyCode::Home => {
                self.position = 0.;
                self.ended = false;
                self.paused = false;
            }
            KeyCode::Char('m') => {
                self.muted = !self.muted;
                if self.paused || self.ended || !self.has_audio {
                    return;
                }
            }
            KeyCode::Left | KeyCode::Right => {
                self.position =
                    (self.position + if key == KeyCode::Left { -5. } else { 5. }).max(0.);
                if let Some(duration) = self.duration {
                    self.position = self.position.min((duration - 0.1).max(0.));
                }
                self.ended = false;
            }
            _ => return,
        }
        self.restart();
    }

    pub fn position(&self) -> String {
        fn time(s: f64) -> String {
            let s = s as u64;
            format!("{}:{:02}", s / 60, s % 60)
        }
        let now = time(self.position);
        match self.duration {
            Some(end) => format!("{now} / {}", time(end)),
            None => now,
        }
    }

    pub fn footer(&self) -> String {
        let action = if self.ended {
            "replay"
        } else if self.paused {
            "play"
        } else {
            "pause"
        };
        let sound = if !self.has_audio {
            "no audio"
        } else if self.muted {
            "m: unmute"
        } else {
            "m: mute"
        };
        format!(" Space: {action} · ←/→: 5s · {sound} · r: restart · q: close ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{directory_view::Action, navigation::Document};
    use std::time::{Duration, Instant};

    #[test]
    fn mp4_uses_preview_and_player_instead_of_binary_view() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.MP4");
        std::fs::write(&path, b"\0invalid mp4").unwrap();
        let mut document = Document::load(dir.path().into(), Default::default()).unwrap();
        let view = document.directory_view.as_mut().unwrap();
        let wide = Rect::new(0, 0, 124, 30);
        assert!(view.movie_preview(Rect::new(0, 0, 80, 30)).is_none());
        let (file, pane) = view.movie_preview(wide).unwrap();
        assert_eq!(file, path.canonicalize().unwrap());
        assert_eq!(pane, Rect::new(40, 0, 84, 30));
        assert!(view.footer().to_string().contains("Silent preview"));
        assert!(matches!(view.key(KeyCode::Enter).unwrap(), Action::Open(_)));
        let movie = Document::load(path, Default::default()).unwrap();
        assert!(movie.movie && movie.hex.is_none() && movie.input.is_empty());
    }

    #[test]
    fn decoder_plays_pauses_seeks_and_stops_when_covered() {
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=128x72:rate=20",
                "-t",
                "2",
                "-c:v",
                "mpeg4",
            ])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let picker = Picker::halfblocks();
        let mut active = None;
        let area = Rect::new(0, 0, 125, 32);
        Player::update(&mut active, Some((&path, area, true)), Some(&picker));
        let player = active.as_ref().unwrap();
        assert!(player.muted && !player.decoder.as_ref().unwrap().audio);
        Player::update(&mut active, Some((&path, area, false)), Some(&picker));
        let player = active.as_mut().unwrap();
        let wait_for = |p: &mut Player, ready: fn(&Player) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready(p) {
                p.poll(&picker);
                assert!(p.error.is_none(), "{:?}", p.error);
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(10));
            }
        };
        wait_for(player, |p| p.position > 0. && p.frame.is_some());
        assert_eq!(player.frame.as_ref().unwrap().size(), (121, 30).into());
        player.key(KeyCode::Char(' '));
        assert!(player.paused && !player.playing());
        player.key(KeyCode::Left);
        wait_for(player, |p| !p.playing());
        assert!(player.paused && player.position < 0.2);
        player.key(KeyCode::Char(' '));
        assert!(player.playing());
        player.suspend();
        assert!(!player.playing());
        player.resume();
        assert!(player.playing());
        player.key(KeyCode::Char('r'));
        assert_eq!(player.position, 0.);
        Player::update(&mut active, None, None);
        assert!(active.is_none());
    }
}
