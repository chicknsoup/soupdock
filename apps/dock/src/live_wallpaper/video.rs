//! Zero-CPU hardware-accelerated Video Live Wallpaper engine powered by WinRT
//! `MediaPlayer::GetSurface(&compositor)` + DirectComposition (`SpriteVisual` +
//! `DesktopWindowTarget`).
//!
//! DWM and the GPU hardware video decoder composite frames directly onto each
//! monitor's `HostWindow` without any CPU frame loop or buffer copies.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result};
use windows::{
    Foundation::{Size, TypedEventHandler, Uri},
    Media::{
        Core::MediaSource,
        Playback::{MediaPlayer, MediaPlayerSurface},
    },
    UI::Composition::{CompositionStretch, Compositor, Desktop::DesktopWindowTarget, SpriteVisual},
    Win32::{Foundation::HWND, System::WinRT::Composition::ICompositorDesktopInterop},
    core::{HSTRING, Interface},
};
use windows_numerics::Vector2;

use super::host::{DisplayInfo, HostWindow};

struct MonitorVisual {
    _target: DesktopWindowTarget,
    visual: SpriteVisual,
    paused: bool,
}

/// Single hardware-decoded video stream bound directly to DirectComposition
/// visuals across all target displays (zero CPU frame loop).
pub struct VideoEngine {
    _compositor: Compositor,
    _surface: MediaPlayerSurface,
    player: MediaPlayer,
    monitors: Vec<MonitorVisual>,
    failed: Arc<AtomicBool>,
    playing: bool,
}

impl VideoEngine {
    pub fn new(
        windows: &[HostWindow],
        displays: &[DisplayInfo],
        path: &str,
        mute: bool,
        volume_pct: u32,
    ) -> Result<Self> {
        let compositor = Compositor::new().context("Compositor::new failed")?;
        let interop: ICompositorDesktopInterop = compositor.cast()?;

        let max_w = displays.iter().map(|d| d.width()).max().unwrap_or(1920) as f32;
        let max_h = displays.iter().map(|d| d.height()).max().unwrap_or(1080) as f32;

        let player = MediaPlayer::new().context("MediaPlayer::new failed")?;
        player.SetIsLoopingEnabled(true)?;
        player.SetIsMuted(mute)?;
        player.SetVolume((volume_pct.min(100) as f64) / 100.0)?;
        player.SetSurfaceSize(Size {
            Width: max_w,
            Height: max_h,
        })?;

        let failed = Arc::new(AtomicBool::new(false));
        let fail_flag = Arc::clone(&failed);
        player.MediaFailed(&TypedEventHandler::new(move |_, _| {
            fail_flag.store(true, Ordering::Release);
            Ok(())
        }))?;

        let surface = player
            .GetSurface(&compositor)
            .context("MediaPlayer::GetSurface failed")?;
        let comp_surface = surface.CompositionSurface()?;
        let brush = compositor.CreateSurfaceBrushWithSurface(&comp_surface)?;
        brush.SetStretch(CompositionStretch::UniformToFill)?;

        let mut monitors = Vec::with_capacity(windows.len());
        for win in windows {
            let target = unsafe { create_target(&interop, win.hwnd)? };
            let visual = compositor.CreateSpriteVisual()?;
            visual.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
            visual.SetBrush(&brush)?;
            target.SetRoot(&visual)?;
            monitors.push(MonitorVisual {
                _target: target,
                visual,
                paused: false,
            });
        }

        let uri_str = path_to_file_uri(path);
        let uri = Uri::CreateUri(&HSTRING::from(uri_str))
            .with_context(|| format!("invalid video path URI: {path}"))?;
        let source = MediaSource::CreateFromUri(&uri)?;
        player.SetSource(&source)?;
        player.Play()?;

        Ok(Self {
            _compositor: compositor,
            _surface: surface,
            player,
            monitors,
            failed,
            playing: true,
        })
    }

    pub fn set_audio(&self, mute: bool, volume_pct: u32) {
        let _ = self.player.SetIsMuted(mute);
        let _ = self.player.SetVolume((volume_pct.min(100) as f64) / 100.0);
    }

    /// Updates per-monitor visibility (so DWM skips occluded displays) and
    /// pauses the hardware video decoder completely when every display is paused.
    pub fn apply_pause_states(&mut self, states: &[bool]) {
        if self.failed.load(Ordering::Acquire) {
            return;
        }
        let mut any_active = false;
        for (idx, mon) in self.monitors.iter_mut().enumerate() {
            let paused = states.get(idx).copied().unwrap_or(false);
            if !paused {
                any_active = true;
            }
            if mon.paused != paused {
                mon.paused = paused;
                let _ = mon.visual.SetIsVisible(!paused);
            }
        }
        if self.playing != any_active {
            self.playing = any_active;
            if any_active {
                let _ = self.player.Play();
            } else {
                let _ = self.player.Pause();
            }
        }
    }
}

impl Drop for VideoEngine {
    fn drop(&mut self) {
        let _ = self.player.Pause();
        let _ = self.player.Close();
    }
}

unsafe fn create_target(
    interop: &ICompositorDesktopInterop,
    hwnd: HWND,
) -> windows::core::Result<DesktopWindowTarget> {
    unsafe { interop.CreateDesktopWindowTarget(hwnd, false) }
}

fn path_to_file_uri(path: &str) -> String {
    if path.starts_with("file://") {
        return path.to_owned();
    }
    let normalized = path.replace('\\', "/");
    let encoded = normalized
        .replace('%', "%25")
        .replace(' ', "%20")
        .replace('#', "%23")
        .replace('?', "%3F");
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}
