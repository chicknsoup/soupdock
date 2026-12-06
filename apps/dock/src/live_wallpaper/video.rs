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
    _visual: SpriteVisual,
}

/// Single hardware-decoded video stream bound directly to DirectComposition
/// visuals across all target displays (zero CPU frame loop).
pub struct VideoEngine {
    _compositor: Compositor,
    _surface: MediaPlayerSurface,
    player: MediaPlayer,
    _monitors: Vec<MonitorVisual>,
    first_frame_ready: bool,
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
        player.SetAutoPlay(true)?;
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
        player.MediaOpened(&TypedEventHandler::new(
            move |sender: windows::core::Ref<'_, MediaPlayer>, _| {
                if let Some(mp) = sender.as_ref() {
                    let _ = mp.Play();
                }
                Ok(())
            },
        ))?;

        let surface = player
            .GetSurface(&compositor)
            .context("MediaPlayer::GetSurface failed")?;
        let comp_surface = surface.CompositionSurface()?;
        let brush = compositor.CreateSurfaceBrushWithSurface(&comp_surface)?;
        brush.SetStretch(CompositionStretch::UniformToFill)?;

        let mut monitors = Vec::with_capacity(windows.len());
        for (win, disp) in windows.iter().zip(displays.iter()) {
            let target = unsafe { create_target(&interop, win.hwnd)? };
            let visual = compositor.CreateSpriteVisual()?;
            visual.SetSize(Vector2 {
                X: disp.width() as f32,
                Y: disp.height() as f32,
            })?;
            visual.SetRelativeSizeAdjustment(Vector2 { X: 1.0, Y: 1.0 })?;
            visual.SetBrush(&brush)?;
            target.SetRoot(&visual)?;
            monitors.push(MonitorVisual {
                _target: target,
                _visual: visual,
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
            _monitors: monitors,
            first_frame_ready: false,
            failed,
            playing: true,
        })
    }

    pub fn set_audio(&self, mute: bool, volume_pct: u32) {
        let _ = self.player.SetIsMuted(mute);
        let _ = self.player.SetVolume((volume_pct.min(100) as f64) / 100.0);
    }

    /// Keeps every monitor's `SpriteVisual` visible (so the top Menu Bar and
    /// bottom Dock glass backdrops always sample the live wallpaper's frozen
    /// frame instead of flashing back to the static Windows wallpaper), and
    /// pauses the hardware video decoder whenever every display is covered —
    /// only after at least one real video frame has been decoded so the surface
    /// is never stuck black on startup.
    pub fn apply_pause_states(&mut self, states: &[bool]) {
        if self.failed.load(Ordering::Acquire) {
            return;
        }
        if !self.first_frame_ready {
            // `Duration` is in 100ns ticks; > 1_000_000 (100ms) guarantees the
            // GPU decoder has presented at least one real frame to the surface.
            let pos_100ns = self
                .player
                .PlaybackSession()
                .and_then(|s| s.Position())
                .map(|t| t.Duration)
                .unwrap_or(0);
            if pos_100ns < 1_000_000 {
                return;
            }
            self.first_frame_ready = true;
        }
        let any_active = states.iter().any(|&paused| !paused);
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
    // `isTopmost = true` places the DirectComposition visual tree ABOVE the
    // HWND's GDI redirection bitmap (passing `false` hides the video behind
    // the opaque black redirection surface).
    unsafe { interop.CreateDesktopWindowTarget(hwnd, true) }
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
