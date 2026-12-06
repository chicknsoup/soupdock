//! Live wallpaper preferences (Video + Procedural HLSL Shader), stored under
//! `liveWallpaper` in the shared configuration file.

use serde::{Deserialize, Serialize};

/// Which live wallpaper engine is active.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveWallpaperMode {
    Video,
    Shader,
    #[default]
    #[serde(other)]
    Off,
}

/// Built-in HLSL procedural wallpaper presets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ShaderPreset {
    MeshGradient,
    AudioWaves,
    Starfield,
    SakuraNight,
    LiquidGlass,
    CyberGrid,
    RainGlass,
    Snowfall,
    #[default]
    #[serde(other)]
    Aurora,
}

/// Which monitors host the live wallpaper.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LiveWallpaperDisplays {
    Primary,
    #[default]
    #[serde(other)]
    All,
}

/// Live wallpaper configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[serde(rename_all = "camelCase")]
pub struct LiveWallpaperConfig {
    pub mode: LiveWallpaperMode,
    /// Local path to a video file (`.mp4`, `.mkv`, `.mov`, `.webm`, etc.).
    pub video_path: Option<String>,
    /// Active procedural shader preset when `mode == Shader`.
    pub shader_preset: ShaderPreset,
    /// Shader animation speed percentage (`25..=200`, default `100`).
    pub shader_speed: u32,
    /// React to live WASAPI system audio peak when `mode == Shader`.
    pub audio_reactive: bool,
    /// Tint procedural shaders with the active track's album-art accent color.
    pub sync_music_accent: bool,
    /// Target frame rate cap (`15..=60`, default `30`).
    pub fps_cap: u32,
    /// Mute video audio track (on by default so wallpaper never interrupts apps).
    pub mute: bool,
    /// Video volume percentage (`0..=100`, used when `mute == false`).
    pub volume: u32,
    /// Automatically pause a display's wallpaper when a fullscreen app covers it.
    pub pause_on_fullscreen: bool,
    /// Automatically pause a display's wallpaper when a maximized window covers it.
    pub pause_on_maximized: bool,
    /// Automatically pause live wallpapers while running on battery / Battery Saver.
    pub pause_on_battery: bool,
    /// Run on all connected displays (each pausing independently) or primary only.
    pub displays: LiveWallpaperDisplays,
}

impl Default for LiveWallpaperConfig {
    fn default() -> Self {
        Self {
            mode: LiveWallpaperMode::Off,
            video_path: None,
            shader_preset: ShaderPreset::Aurora,
            shader_speed: 100,
            audio_reactive: true,
            sync_music_accent: true,
            fps_cap: 30,
            mute: true,
            volume: 50,
            pause_on_fullscreen: true,
            pause_on_maximized: true,
            pause_on_battery: true,
            displays: LiveWallpaperDisplays::All,
        }
    }
}

impl LiveWallpaperConfig {
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.video_path = self
            .video_path
            .map(|path| path.trim().to_owned())
            .filter(|path| !path.is_empty());
        self.shader_speed = self.shader_speed.clamp(25, 200);
        self.fps_cap = self.fps_cap.clamp(15, 60);
        self.volume = self.volume.clamp(0, 100);
        self
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        match self.mode {
            LiveWallpaperMode::Off => false,
            LiveWallpaperMode::Shader => true,
            LiveWallpaperMode::Video => self.video_path.is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_and_safe() {
        let cfg = LiveWallpaperConfig::default();
        assert_eq!(cfg.mode, LiveWallpaperMode::Off);
        assert!(!cfg.is_active());
        assert!(cfg.mute);
        assert!(cfg.pause_on_fullscreen);
        assert!(cfg.pause_on_maximized);
        assert!(cfg.pause_on_battery);
        assert_eq!(cfg.displays, LiveWallpaperDisplays::All);
    }

    #[test]
    fn sanitize_clamps_ranges_and_trims_path() {
        let cfg = LiveWallpaperConfig {
            mode: LiveWallpaperMode::Video,
            video_path: Some("   ".into()),
            shader_speed: 999,
            fps_cap: 240,
            volume: 150,
            ..Default::default()
        }
        .sanitized();
        assert_eq!(cfg.video_path, None);
        assert!(!cfg.is_active());
        assert_eq!(cfg.shader_speed, 200);
        assert_eq!(cfg.fps_cap, 60);
        assert_eq!(cfg.volume, 100);
    }
}
