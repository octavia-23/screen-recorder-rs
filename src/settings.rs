use std::env;
use std::fs;
use std::path::PathBuf;

const RESOLUTIONS: [&str; 6] = ["Native", "2160p", "1440p", "1080p", "720p", "480p"];
const FPS_OPTIONS: [u32; 4] = [30, 60, 120, 144];
const BITRATE_OPTIONS: [u32; 4] = [10, 25, 50, 100];
const CODECS: [&str; 2] = ["H264", "HEVC"];

const SETTINGS_DIR_NAME: &str = "Recorder";
const SETTINGS_FILE_NAME: &str = "settings.ini";
const LOCAL_FALLBACK_DIR: &str = "recorder-settings";

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub resolution: String,
    pub fps: u32,
    pub bitrate: u32,
    pub codec: String,
    pub show_cursor: bool,
    pub system_audio: bool,
    pub microphone: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            resolution: "Native".to_string(),
            fps: 60,
            bitrate: 50,
            codec: "H264".to_string(),
            show_cursor: true,
            system_audio: true,
            microphone: false,
        }
    }
}

pub fn load() -> Settings {
    let mut settings = Settings::default();
    let Ok(bytes) = fs::read(settings_path()) else {
        return settings;
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        settings.apply(key.trim(), value.trim());
    }
    settings
}

impl Settings {
    pub fn save(&self) {
        let dir = settings_dir();
        if fs::create_dir_all(&dir).is_err() {
            return;
        }
        let body = format!(
            "resolution={}\nfps={}\nbitrate={}\ncodec={}\nshow_cursor={}\nsystem_audio={}\nmicrophone={}\n",
            self.resolution,
            self.fps,
            self.bitrate,
            self.codec,
            self.show_cursor,
            self.system_audio,
            self.microphone,
        );
        let _ = fs::write(dir.join(SETTINGS_FILE_NAME), body);
    }

    fn apply(&mut self, key: &str, value: &str) {
        match key {
            "resolution" => {
                if RESOLUTIONS.contains(&value) {
                    self.resolution = value.to_string();
                }
            }
            "fps" => {
                if let Some(fps) = parse_choice(value, &FPS_OPTIONS) {
                    self.fps = fps;
                }
            }
            "bitrate" => {
                if let Some(bitrate) = parse_choice(value, &BITRATE_OPTIONS) {
                    self.bitrate = bitrate;
                }
            }
            "codec" => {
                if CODECS.contains(&value) {
                    self.codec = value.to_string();
                }
            }
            "show_cursor" => {
                if let Some(show_cursor) = parse_bool(value) {
                    self.show_cursor = show_cursor;
                }
            }
            "system_audio" => {
                if let Some(system_audio) = parse_bool(value) {
                    self.system_audio = system_audio;
                }
            }
            "microphone" => {
                if let Some(microphone) = parse_bool(value) {
                    self.microphone = microphone;
                }
            }
            _ => {}
        }
    }
}

fn parse_choice(value: &str, allowed: &[u32]) -> Option<u32> {
    let parsed = value.parse::<u32>().ok()?;
    allowed.contains(&parsed).then_some(parsed)
}

fn parse_bool(value: &str) -> Option<bool> {
    if value.eq_ignore_ascii_case("true") {
        Some(true)
    } else if value.eq_ignore_ascii_case("false") {
        Some(false)
    } else {
        None
    }
}

fn settings_dir() -> PathBuf {
    if let Some(appdata) = env::var_os("APPDATA").filter(|value| !value.is_empty()) {
        return PathBuf::from(appdata).join(SETTINGS_DIR_NAME);
    }
    if let Some(profile) = env::var_os("USERPROFILE").filter(|value| !value.is_empty()) {
        return PathBuf::from(profile)
            .join("AppData")
            .join("Roaming")
            .join(SETTINGS_DIR_NAME);
    }
    PathBuf::from(LOCAL_FALLBACK_DIR)
}

fn settings_path() -> PathBuf {
    settings_dir().join(SETTINGS_FILE_NAME)
}
