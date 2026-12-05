//! Windows media sessions are read on a dedicated MTA worker. Event callbacks
//! only mark the state dirty and wake the worker, even during bursts.

use muelle_shell::{icons::IconImage, imagery};
use std::{
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows::{
    Foundation::TypedEventHandler,
    Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    },
    Storage::Streams::{DataReader, IRandomAccessStreamReference},
    Win32::{
        Foundation::{HWND, LPARAM, WPARAM},
        System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize},
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::RuntimeType,
};
use windows_future::IAsyncOperation;

const SESSION: u8 = 1;
const TRACK: u8 = 2;
const PLAYBACK: u8 = 4;
const TIMELINE: u8 = 8;
const TIMEOUT: Duration = Duration::from_secs(3);

/// A local monotonic anchor, advanced without querying the player on each tick.
#[derive(Clone, Copy, Debug)]
pub struct Timeline {
    position: Duration,
    pub duration: Duration,
    recorded: Instant,
    rate: f64,
    seek: Option<SeekRange>,
}

impl PartialEq for Timeline {
    fn eq(&self, other: &Self) -> bool {
        self.position == other.position
            && self.duration == other.duration
            && self.rate == other.rate
            && self.seek == other.seek
            && (self.rate == 0.0 || self.recorded == other.recorded)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SeekRange {
    start: i64,
    end: i64,
    minimum: i64,
    maximum: i64,
}
impl SeekRange {
    fn new(start: i64, end: i64, minimum: i64, maximum: i64) -> Option<Self> {
        end.checked_sub(start).filter(|length| *length > 0)?;
        let (minimum, maximum) = (minimum.max(start), maximum.min(end));
        (minimum < maximum).then_some(Self {
            start,
            end,
            minimum,
            maximum,
        })
    }
    fn position(self, fraction: f64) -> Option<i64> {
        if !fraction.is_finite() {
            return None;
        }
        let offset = ((self.end - self.start) as f64 * fraction.clamp(0.0, 1.0)).round() as i64;
        Some(
            self.start
                .saturating_add(offset)
                .clamp(self.minimum, self.maximum),
        )
    }
}

impl Timeline {
    fn new(start: i64, end: i64, position: i64, age: Duration, rate: f64) -> Option<Self> {
        let length = end.checked_sub(start).filter(|length| *length > 0)?;
        let duration = Duration::from_secs_f64(length as f64 / 10_000_000.0);
        let relative = position.clamp(start, end).checked_sub(start)?;
        let rate = if rate.is_finite() { rate } else { 1.0 };
        let seconds = (relative as f64 / 10_000_000.0 + age.as_secs_f64() * rate)
            .clamp(0.0, duration.as_secs_f64());
        Some(Self {
            position: Duration::from_secs_f64(seconds),
            duration,
            recorded: Instant::now(),
            rate,
            seek: None,
        })
    }

    pub fn position_at(self, now: Instant) -> Duration {
        Duration::from_secs_f64(
            (self.position.as_secs_f64()
                + now.saturating_duration_since(self.recorded).as_secs_f64() * self.rate)
                .clamp(0.0, self.duration.as_secs_f64()),
        )
    }

    pub fn advancing(self, now: Instant) -> bool {
        let position = self.position_at(now);
        (self.rate > 0.0 && position < self.duration) || (self.rate < 0.0 && !position.is_zero())
    }
    pub fn seekable(self) -> bool {
        self.seek.is_some()
    }
    pub fn same_range(self, other: Self) -> bool {
        self.duration == other.duration && self.seek == other.seek
    }
    /// Local drag feedback only; the authoritative player snapshot replaces it.
    pub fn preview(mut self, fraction: f64) -> Self {
        if let Some(position) = self.seek.and_then(|range| range.position(fraction)) {
            let start = self.seek.map_or(0, |range| range.start);
            self.position = Duration::from_secs_f64((position - start) as f64 / 10_000_000.0);
            self.recorded = Instant::now();
            self.rate = 0.0;
        }
        self
    }
}

fn timeline_age(updated: i64, now: SystemTime) -> Duration {
    const UNIX_OFFSET: u128 = 116_444_736_000_000_000;
    if updated <= 0 {
        return Duration::ZERO;
    }
    let ticks = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() / 100 + UNIX_OFFSET)
        .unwrap_or(0)
        .saturating_sub(updated as u128);
    Duration::from_secs_f64(ticks as f64 / 10_000_000.0)
}

#[derive(Clone, Copy)]
pub enum Control {
    Previous,
    PlayPause,
    Next,
}

#[derive(Clone, Default, PartialEq)]
pub struct Track {
    generation: u64,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub previous: bool,
    pub toggle: bool,
    pub next: bool,
    pub artwork: Option<Arc<IconImage>>,
    pub accent: Option<(u8, u8, u8)>,
    pub timeline: Option<Timeline>,
}

/// Samples a small grid from a decoded BGRA album cover and picks a readable,
/// vibrant accent color `(r, g, b)` suitable for dark & light Island surfaces.
pub fn extract_accent_rgb(image: &IconImage) -> Option<(u8, u8, u8)> {
    let (w, h) = (image.width as usize, image.height as usize);
    if w == 0 || h == 0 || image.bgra.len() < w * h * 4 {
        return None;
    }
    let step_x = (w / 10).max(1);
    let step_y = (h / 10).max(1);
    let mut sum_r = 0.0_f64;
    let mut sum_g = 0.0_f64;
    let mut sum_b = 0.0_f64;
    let mut sum_w = 0.0_f64;
    let mut best_score = 0.0_f64;
    let mut best_rgb = None;

    for y in (0..h).step_by(step_y) {
        for x in (0..w).step_by(step_x) {
            let idx = (y * w + x) * 4;
            let a = image.bgra[idx + 3];
            if a < 128 {
                continue;
            }
            let alpha = f64::from(a) / 255.0;
            let b = (f64::from(image.bgra[idx]) / alpha).clamp(0.0, 255.0);
            let g = (f64::from(image.bgra[idx + 1]) / alpha).clamp(0.0, 255.0);
            let r = (f64::from(image.bgra[idx + 2]) / alpha).clamp(0.0, 255.0);
            let max_c = r.max(g).max(b);
            let min_c = r.min(g).min(b);
            let chroma = max_c - min_c;
            let sat = if max_c > 1.0 { chroma / max_c } else { 0.0 };
            let luma = (0.299 * r + 0.587 * g + 0.114 * b) / 255.0;
            // Filter out near-black, near-white, and muddy gray pixels.
            if !(0.12..=0.92).contains(&luma) || sat < 0.16 {
                continue;
            }
            let luma_weight = 1.0 - (luma - 0.55).abs() * 1.4;
            let weight = (sat * sat * luma_weight.max(0.1)).max(0.01);
            sum_r += r * weight;
            sum_g += g * weight;
            sum_b += b * weight;
            sum_w += weight;
            if weight > best_score {
                best_score = weight;
                best_rgb = Some((r, g, b));
            }
        }
    }

    let (r, g, b) = if sum_w > 0.0 {
        // Blend weighted average with the most vibrant sample so the result stays punchy.
        let (ar, ag, ab) = (sum_r / sum_w, sum_g / sum_w, sum_b / sum_w);
        if let Some((br, bg, bb)) = best_rgb {
            (
                ar * 0.55 + br * 0.45,
                ag * 0.55 + bg * 0.45,
                ab * 0.55 + bb * 0.45,
            )
        } else {
            (ar, ag, ab)
        }
    } else {
        return None;
    };

    // Ensure comfortable brightness on dark Island backgrounds.
    let luma = (0.299 * r + 0.587 * g + 0.114 * b) / 255.0;
    let boost = if luma < 0.45 && luma > 0.01 {
        (0.52 / luma).min(1.6)
    } else {
        1.0
    };
    Some((
        (r * boost).clamp(0.0, 255.0).round() as u8,
        (g * boost).clamp(0.0, 255.0).round() as u8,
        (b * boost).clamp(0.0, 255.0).round() as u8,
    ))
}

impl Track {
    pub fn same_item(&self, other: &Self) -> bool {
        self.generation == other.generation
    }
    pub fn seekable(&self) -> bool {
        self.timeline.is_some_and(Timeline::seekable)
    }
    pub fn same_seek_target(&self, other: &Self) -> bool {
        self.same_item(other)
            && self.seekable()
            && self
                .timeline
                .zip(other.timeline)
                .is_some_and(|(a, b)| a.same_range(b))
    }
    pub fn same_content(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.title == other.title
            && self.artist == other.artist
            && self.playing == other.playing
            && self.previous == other.previous
            && self.toggle == other.toggle
            && self.next == other.next
            && self.seekable() == other.seekable()
            && match (&self.artwork, &other.artwork) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
    }
}

#[cfg(test)]
impl Track {
    pub fn test_fixture() -> Self {
        Self {
            title: "A deliberately long track title for clipping".into(),
            artist: "Artist".into(),
            playing: true,
            previous: true,
            toggle: true,
            next: true,
            timeline: Timeline::new(0, 2_400_000_000, 420_000_000, Duration::ZERO, 1.0).map(
                |mut timeline| {
                    timeline.seek = SeekRange::new(0, 2_400_000_000, 0, 2_400_000_000);
                    timeline
                },
            ),
            ..Default::default()
        }
    }
}

/// The supplied fallback is bundled, so it works offline and after installation.
pub fn artwork(track: &Track) -> Option<&IconImage> {
    static FALLBACK: OnceLock<Option<IconImage>> = OnceLock::new();
    track.artwork.as_deref().or_else(|| {
        FALLBACK
            .get_or_init(|| {
                imagery::decode(
                    include_bytes!("../../../assets/media-fallback.png"),
                    128,
                    1_000_000,
                )
                .map(imagery::circular)
            })
            .as_ref()
    })
}

fn read_artwork(thumbnail: IRandomAccessStreamReference) -> Option<Arc<IconImage>> {
    let stream =
        complete_with_timeout(thumbnail.OpenReadAsync().ok()?, Duration::from_millis(400))?;
    let size = stream.Size().ok()?;
    // Reject oversized streams before allocating or asking Windows to decode.
    if size == 0 || size > 2 * 1024 * 1024 {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0).ok()?).ok()?;
    if complete_with_timeout(
        reader.LoadAsync(size as u32).ok()?,
        Duration::from_millis(400),
    )? != size as u32
    {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    imagery::decode(&bytes, 128, 16_000_000)
        .map(imagery::circular)
        .map(Arc::new)
}

#[derive(Clone)]
struct Events {
    wake: SyncSender<()>,
    dirty: Arc<AtomicU8>,
}

impl Events {
    fn mark(&self, flags: u8) {
        self.dirty.fetch_or(flags, Ordering::Release);
        let _ = self.wake.try_send(());
    }
}

pub struct Watch {
    window: Arc<AtomicIsize>,
    state: Arc<Mutex<Option<Track>>>,
    events: Events,
    commands: SyncSender<(u64, Control)>,
    seek: Arc<Mutex<SeekMailbox>>,
    progress: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
struct SeekRequest {
    #[allow(dead_code)]
    generation: u64,
    fraction: f64,
    serial: u64,
}
#[derive(Default)]
struct SeekMailbox {
    pending: Option<SeekRequest>,
    serial: u64,
    completed: Option<(u64, bool)>,
}
struct Requests {
    buttons: Receiver<(u64, Control)>,
    seek: Arc<Mutex<SeekMailbox>>,
}

impl Watch {
    #[cfg(test)]
    pub fn test_snapshot(track: Track) -> Self {
        let (wake, _inbox) = mpsc::sync_channel(1);
        let (commands, _requests) = mpsc::sync_channel(4);
        Self {
            window: Arc::new(AtomicIsize::new(0)),
            state: Arc::new(Mutex::new(Some(track))),
            events: Events {
                wake,
                dirty: Arc::new(AtomicU8::new(0)),
            },
            commands,
            seek: Arc::new(Mutex::new(SeekMailbox::default())),
            progress: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn start(hwnd: HWND, message: u32) -> Option<Self> {
        let window = Arc::new(AtomicIsize::new(hwnd.0 as isize));
        let state = Arc::new(Mutex::new(None));
        let progress = Arc::new(AtomicBool::new(false));
        let (wake, inbox) = mpsc::sync_channel(1);
        let (commands, requests) = mpsc::sync_channel(4);
        let seek = Arc::new(Mutex::new(SeekMailbox::default()));
        let requests = Requests {
            buttons: requests,
            seek: seek.clone(),
        };
        let events = Events {
            wake,
            dirty: Arc::new(AtomicU8::new(0)),
        };
        {
            let (window, state, events) = (window.clone(), state.clone(), events.clone());
            let progress = progress.clone();
            thread::Builder::new()
                .name("muelle-media".into())
                .spawn(move || {
                    // SAFETY: This is a new thread. The apartment is kept alive
                    // until all of the worker's WinRT objects have been dropped.
                    if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok() {
                        run(
                            &window, message, &state, &events, &inbox, &requests, &progress,
                        );
                        unsafe { RoUninitialize() };
                    }
                })
                .ok()?;
        }
        Some(Self {
            window,
            state,
            events,
            commands,
            seek,
            progress,
        })
    }

    pub fn snapshot(&self) -> Option<Track> {
        self.state.lock().ok().and_then(|state| state.clone())
    }

    /// Subscribe only while the music popup is visible. Closing it also stops
    /// timeline reads, independently of the existing metadata/playback watch.
    pub fn show_progress(&self, visible: bool) {
        if self.progress.swap(visible, Ordering::AcqRel) != visible {
            self.events.mark(TIMELINE);
        }
    }

    pub fn send(&self, track: &Track, control: Control) {
        if self.commands.try_send((track.generation, control)).is_ok() {
            if matches!(control, Control::Previous | Control::Next)
                && let Ok(mut mailbox) = self.seek.lock()
            {
                mailbox.pending = None;
            }
            self.events.mark(0);
        }
    }
    pub fn seek(&self, track: &Track, fraction: f64) -> Option<u64> {
        if !track.seekable() || !fraction.is_finite() {
            return None;
        }
        let serial = {
            let mut mailbox = self.seek.lock().ok()?;
            // One pending destination replaces older seeks while a player is
            // busy. No player API, artwork or allocation under this UI lock.
            mailbox.serial = mailbox.serial.wrapping_add(1);
            let serial = mailbox.serial;
            mailbox.pending = Some(SeekRequest {
                generation: track.generation,
                fraction: fraction.clamp(0.0, 1.0),
                serial,
            });
            serial
        };
        self.events.mark(0);
        Some(serial)
    }
    pub fn seek_result(&self, serial: u64) -> Option<bool> {
        self.seek
            .lock()
            .ok()
            .and_then(|mailbox| mailbox.completed)
            .filter(|(completed, _)| *completed >= serial)
            .map(|(_, accepted)| accepted)
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // The worker can be inside a media app's asynchronous operation.
        self.window.store(0, Ordering::Release);
        self.events.mark(0);
    }
}

fn complete<T: RuntimeType>(operation: IAsyncOperation<T>) -> Option<T> {
    complete_with_timeout(operation, TIMEOUT)
}

fn complete_with_timeout<T: RuntimeType>(
    operation: IAsyncOperation<T>,
    timeout: Duration,
) -> Option<T> {
    let (send, receive) = mpsc::channel();
    operation
        .SetCompleted(&windows_future::AsyncOperationCompletedHandler::<T>::new(
            move |_, _| {
                // Only a wake-up crosses threads. Non-agile streams and all other
                // WinRT results are retrieved on the worker's original apartment.
                let _ = send.send(());
                Ok(())
            },
        ))
        .ok()?;
    match receive.recv_timeout(timeout) {
        Ok(()) => operation.GetResults().ok(),
        Err(_) => {
            let _ = operation.Cancel();
            None
        }
    }
}

struct Current {
    session: Session,
    track_event: Option<i64>,
    playback_event: Option<i64>,
    timeline_event: Option<i64>,
    title: String,
    artist: String,
    artwork: Option<Arc<IconImage>>,
    accent: Option<(u8, u8, u8)>,
    last_timeline: Option<Timeline>,
}

impl Current {
    fn new(session: Session, events: &Events) -> Self {
        let track = events.clone();
        let playback = events.clone();
        let track_event = session
            .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                track.mark(TRACK);
                Ok(())
            }))
            .ok();
        let playback_event = session
            .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                playback.mark(PLAYBACK);
                Ok(())
            }))
            .ok();
        Self {
            session,
            track_event,
            playback_event,
            timeline_event: None,
            title: String::new(),
            artist: String::new(),
            artwork: None,
            accent: None,
            last_timeline: None,
        }
    }

    fn update_track(&mut self) -> bool {
        // A failed read belongs to this metadata change, not to the previous
        // song. Never pair yesterday's title/artist with the current session.
        let prev_title = std::mem::take(&mut self.title);
        let prev_artist = std::mem::take(&mut self.artist);
        self.artwork = None;
        self.accent = None;
        if let Some(properties) = self
            .session
            .TryGetMediaPropertiesAsync()
            .ok()
            .and_then(complete)
        {
            self.title = properties
                .Title()
                .map(|value| value.to_string_lossy())
                .unwrap_or_default();
            self.artist = properties
                .Artist()
                .map(|value| value.to_string_lossy())
                .unwrap_or_default();
            self.artwork = properties.Thumbnail().ok().and_then(read_artwork);
            self.accent = self.artwork.as_deref().and_then(extract_accent_rgb);
        }
        let changed = self.title != prev_title || self.artist != prev_artist;
        if changed {
            self.last_timeline = None;
        }
        changed
    }

    fn watch_timeline(&mut self, enabled: bool, events: &Events) {
        if enabled && self.timeline_event.is_none() {
            let events = events.clone();
            self.timeline_event = self
                .session
                .TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| {
                    events.mark(TIMELINE);
                    Ok(())
                }))
                .ok();
        } else if !enabled && let Some(token) = self.timeline_event.take() {
            let _ = self.session.RemoveTimelinePropertiesChanged(token);
        }
    }

    fn snapshot(&mut self, generation: u64, progress: bool) -> Option<Track> {
        let info = self.session.GetPlaybackInfo().ok()?;
        let status = info.PlaybackStatus().ok()?;
        if !matches!(status, Status::Playing | Status::Paused | Status::Changing) {
            return None;
        }
        let playing = matches!(status, Status::Playing | Status::Changing);
        let controls = info.Controls().ok()?;
        let fresh_timeline = progress
            .then(|| {
                let timeline = self.session.GetTimelineProperties().ok()?;
                let rate = if playing {
                    info.PlaybackRate()
                        .ok()
                        .and_then(|rate| rate.Value().ok())
                        .unwrap_or(1.0)
                } else {
                    0.0
                };
                let mut result = Timeline::new(
                    timeline.StartTime().ok()?.Duration,
                    timeline.EndTime().ok()?.Duration,
                    timeline.Position().ok()?.Duration,
                    timeline
                        .LastUpdatedTime()
                        .map(|time| timeline_age(time.UniversalTime, SystemTime::now()))
                        .unwrap_or_default(),
                    rate,
                )?;
                if status != Status::Changing
                    && controls.IsPlaybackPositionEnabled().unwrap_or(false)
                {
                    result.seek = SeekRange::new(
                        timeline.StartTime().ok()?.Duration,
                        timeline.EndTime().ok()?.Duration,
                        timeline.MinSeekTime().ok()?.Duration,
                        timeline.MaxSeekTime().ok()?.Duration,
                    );
                }
                Some(result)
            })
            .flatten();
        let timeline = if progress {
            if let Some(tl) = fresh_timeline {
                self.last_timeline = Some(tl);
                Some(tl)
            } else {
                // Players (e.g. browsers / Electron apps) frequently emit transient
                // zeroed timeline properties while paused or buffering; retain the
                // last known timeline frozen at its position instead of flickering
                // to "Progress unavailable".
                self.last_timeline.map(|mut prev| {
                    prev.position = prev.position_at(Instant::now());
                    prev.rate = 0.0;
                    prev
                })
            }
        } else {
            None
        };
        Some(Track {
            generation,
            title: self.title.clone(),
            artist: self.artist.clone(),
            artwork: self.artwork.clone(),
            accent: self.accent,
            playing,
            timeline,
            previous: controls.IsPreviousEnabled().unwrap_or(false),
            next: controls.IsNextEnabled().unwrap_or(false),
            toggle: controls.IsPlayPauseToggleEnabled().unwrap_or(false)
                || if playing {
                    controls.IsPauseEnabled()
                } else {
                    controls.IsPlayEnabled()
                }
                .unwrap_or(false),
        })
    }

    fn command(&self, control: Control) {
        let operation = match control {
            Control::Previous => self.session.TrySkipPreviousAsync(),
            Control::Next => self.session.TrySkipNextAsync(),
            Control::PlayPause => {
                let Ok(info) = self.session.GetPlaybackInfo() else {
                    return;
                };
                if info
                    .Controls()
                    .and_then(|c| c.IsPlayPauseToggleEnabled())
                    .unwrap_or(false)
                {
                    self.session.TryTogglePlayPauseAsync()
                } else if info
                    .PlaybackStatus()
                    .is_ok_and(|status| matches!(status, Status::Playing | Status::Changing))
                {
                    self.session.TryPauseAsync()
                } else {
                    self.session.TryPlayAsync()
                }
            }
        };
        if let Ok(operation) = operation {
            // Keep commands ordered even if the player acknowledges one slowly.
            let _ = complete(operation);
        }
    }
    fn seek(&self, fraction: f64) -> bool {
        // Revalidate capability and range on the media worker: both can change
        // during an advert or live stream without replacing the session.
        let position = (|| {
            let info = self.session.GetPlaybackInfo().ok()?;
            if info.PlaybackStatus().ok()? == Status::Changing {
                return None;
            }
            if !info.Controls().ok()?.IsPlaybackPositionEnabled().ok()? {
                return None;
            }
            let timeline = self.session.GetTimelineProperties().ok()?;
            SeekRange::new(
                timeline.StartTime().ok()?.Duration,
                timeline.EndTime().ok()?.Duration,
                timeline.MinSeekTime().ok()?.Duration,
                timeline.MaxSeekTime().ok()?.Duration,
            )?
            .position(fraction)
        })();
        position
            .and_then(|position| {
                self.session
                    .TryChangePlaybackPositionAsync(position)
                    .ok()
                    .and_then(complete)
            })
            .unwrap_or(false)
    }
}

impl Drop for Current {
    fn drop(&mut self) {
        if let Some(token) = self.track_event {
            let _ = self.session.RemoveMediaPropertiesChanged(token);
        }
        if let Some(token) = self.playback_event {
            let _ = self.session.RemovePlaybackInfoChanged(token);
        }
        if let Some(token) = self.timeline_event {
            let _ = self.session.RemoveTimelinePropertiesChanged(token);
        }
    }
}

fn run(
    window: &AtomicIsize,
    message: u32,
    state: &Mutex<Option<Track>>,
    events: &Events,
    inbox: &Receiver<()>,
    requests: &Requests,
    progress: &AtomicBool,
) {
    let Some(manager) = Manager::RequestAsync().ok().and_then(complete) else {
        return;
    };
    let sessions = events.clone();
    let current_session = events.clone();
    let sessions_event = manager
        .SessionsChanged(&TypedEventHandler::new(move |_, _| {
            sessions.mark(SESSION);
            Ok(())
        }))
        .ok();
    let current_event = manager
        .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            current_session.mark(SESSION);
            Ok(())
        }))
        .ok();
    let mut current: Option<Current> = None;
    let mut generation: u64 = 0;
    events.mark(SESSION);
    while inbox.recv().is_ok() && window.load(Ordering::Acquire) != 0 {
        let mut dirty = events.dirty.swap(0, Ordering::AcqRel);
        if dirty & SESSION != 0 {
            let session = manager.GetCurrentSession().ok();
            if session.as_ref() != current.as_ref().map(|active| &active.session) {
                current = session.map(|session| Current::new(session, events));
                dirty |= TRACK;
            }
        }
        let progress = progress.load(Ordering::Acquire);
        if let Some(active) = &mut current {
            active.watch_timeline(progress, events);
        }
        if dirty != 0 {
            if dirty & TRACK != 0
                && let Some(current) = &mut current
                && current.update_track()
            {
                generation = generation.wrapping_add(1);
            }
            let latest = current
                .as_mut()
                .and_then(|current| current.snapshot(generation, progress));
            if let Ok(mut snapshot) = state.lock()
                && *snapshot != latest
            {
                *snapshot = latest;
                drop(snapshot);
                let hwnd = window.load(Ordering::Acquire);
                if hwnd != 0 {
                    // SAFETY: Posts a notification by value to the bar. The
                    // message holds no reference to the worker or its data.
                    unsafe {
                        let _ =
                            PostMessageW(Some(HWND(hwnd as *mut _)), message, WPARAM(0), LPARAM(0));
                    }
                }
            }
        }
        let mut navigated = false;
        for (_target, control) in requests.buttons.try_iter().take(4) {
            if window.load(Ordering::Acquire) == 0 {
                break;
            }
            if let Some(active) = &current {
                active.command(control);
                navigated |= matches!(control, Control::Previous | Control::Next);
                events.mark(PLAYBACK | TIMELINE);
            }
        }
        let seek = requests
            .seek
            .lock()
            .ok()
            .and_then(|mut mailbox| mailbox.pending.take());
        if let Some(seek) = seek {
            let accepted = if window.load(Ordering::Acquire) != 0
                && !navigated
                && let Some(active) = &current
            {
                active.seek(seek.fraction)
            } else {
                false
            };
            if let Ok(mut mailbox) = requests.seek.lock() {
                mailbox.completed = Some((seek.serial, accepted));
            }
            // Read once after this user action, including rejection or a player
            // that omits the timeline event. Never add a polling timer.
            events.mark(TIMELINE);
        }
    }
    if let Some(token) = sessions_event {
        let _ = manager.RemoveSessionsChanged(token);
    }
    if let Some(token) = current_event {
        let _ = manager.RemoveCurrentSessionChanged(token);
    }
}

#[cfg(test)]
mod native_probe {
    use super::*;
    use anyhow::Context;

    #[test]
    fn seeking_respects_nonzero_origins_player_limits_and_invalid_ranges() -> anyhow::Result<()> {
        let range = SeekRange::new(100, 1100, 300, 900).context("seek range")?;
        assert_eq!(range.position(0.0), Some(300));
        assert_eq!(range.position(0.5), Some(600));
        assert_eq!(range.position(1.0), Some(900));
        assert_eq!(range.position(-10.0), Some(300));
        assert_eq!(range.position(10.0), Some(900));
        assert_eq!(range.position(f64::NAN), None);
        assert_eq!(range.position(f64::INFINITY), None);
        for (start, end, min, max) in [
            (0, 0, 0, 0),
            (10, 0, 0, 10),
            (0, 100, 0, 0),
            (0, 100, 90, 20),
            (i64::MIN, i64::MAX, 0, 1),
        ] {
            assert!(SeekRange::new(start, end, min, max).is_none());
        }
        let timeline = Track::test_fixture().timeline.context("fixture")?;
        let preview = timeline.preview(0.5);
        assert_eq!(
            preview.position_at(Instant::now() + Duration::from_secs(90)),
            Duration::from_secs(120)
        );
        Ok(())
    }

    #[test]
    fn seek_mailbox_keeps_only_the_latest_destination_and_rejects_unavailable_progress()
    -> anyhow::Result<()> {
        let track = Track::test_fixture();
        let watch = Watch::test_snapshot(track.clone());
        let first = watch.seek(&track, 0.2).context("first seek")?;
        let last = watch.seek(&track, 0.8).context("last seek")?;
        assert!(last > first);
        assert!(watch.seek(&track, f64::NAN).is_none());
        assert!(watch.seek(&Track::default(), 0.5).is_none());
        let mut mailbox = watch
            .seek
            .lock()
            .map_err(|_| anyhow::anyhow!("mailbox poisoned"))?;
        let request = mailbox.pending.take().context("latest destination")?;
        assert_eq!(request.serial, last);
        assert_eq!(request.fraction, 0.8);
        assert_eq!(request.generation, track.generation);
        assert!(mailbox.pending.is_none());
        mailbox.completed = Some((last, true));
        drop(mailbox);
        assert_eq!(watch.seek_result(last), Some(true));
        Ok(())
    }

    #[test]
    fn skipping_tracks_discards_a_queued_seek_but_pausing_does_not() -> anyhow::Result<()> {
        let track = Track::test_fixture();
        let mut watch = Watch::test_snapshot(track.clone());
        let (commands, requests) = mpsc::sync_channel(4);
        watch.commands = commands;
        watch.seek(&track, 0.8).context("queued seek")?;
        watch.send(&track, Control::Next);
        assert!(matches!(requests.try_recv(), Ok((_, Control::Next))));
        assert!(
            watch
                .seek
                .lock()
                .map_err(|_| anyhow::anyhow!("mailbox poisoned"))?
                .pending
                .is_none()
        );
        let serial = watch.seek(&track, 0.4).context("seek while paused")?;
        watch.send(&track, Control::PlayPause);
        assert!(
            watch
                .seek
                .lock()
                .map_err(|_| anyhow::anyhow!("mailbox poisoned"))?
                .pending
                .is_some_and(|request| request.serial == serial)
        );
        Ok(())
    }

    #[test]
    fn seeks_are_invalidated_by_track_changes_or_updated_seek_limits() {
        let track = Track::test_fixture();
        let mut next = track.clone();
        next.generation += 1; // Same session and even the same title can be a new track.
        assert!(!track.same_seek_target(&next));
        next = track.clone();
        if let Some(timeline) = &mut next.timeline {
            timeline.seek = SeekRange::new(0, 2_400_000_000, 600_000_000, 2_400_000_000);
        }
        assert!(!track.same_seek_target(&next));
        assert!(
            track.same_content(&next),
            "changing only range limits needs no visual rebuild"
        );
        next.timeline = None;
        assert!(
            !track.same_content(&next),
            "losing seek support removes the interactive hit area"
        );
    }

    #[test]
    fn progress_uses_source_age_and_playback_rate_then_clamps_at_both_ends() -> anyhow::Result<()> {
        let mut timeline = Timeline::new(
            300_000_000,
            1_500_000_000,
            450_000_000,
            Duration::from_secs(5),
            2.0,
        )
        .context("finite playing timeline")?;
        let anchor = Instant::now();
        timeline.recorded = anchor;
        assert_eq!(timeline.position_at(anchor), Duration::from_secs(25));
        assert_eq!(
            timeline.position_at(anchor + Duration::from_secs(10)),
            Duration::from_secs(45)
        );
        assert!(timeline.advancing(anchor));
        assert_eq!(
            timeline.position_at(anchor + Duration::from_secs(100)),
            Duration::from_secs(120)
        );
        assert!(!timeline.advancing(anchor + Duration::from_secs(100)));
        timeline.rate = -2.0;
        assert_eq!(
            timeline.position_at(anchor + Duration::from_secs(100)),
            Duration::ZERO
        );
        assert!(!timeline.advancing(anchor + Duration::from_secs(100)));
        Ok(())
    }

    #[test]
    fn paused_live_and_invalid_timelines_do_not_invent_progress() -> anyhow::Result<()> {
        let paused = Timeline::new(0, 900_000_000, 150_000_000, Duration::from_secs(300), 0.0)
            .context("finite paused timeline")?;
        assert_eq!(
            paused.position_at(paused.recorded + Duration::from_secs(60)),
            Duration::from_secs(15)
        );
        assert!(!paused.advancing(paused.recorded));
        for (start, end) in [(0, 0), (100, 20), (i64::MIN, i64::MAX)] {
            assert!(Timeline::new(start, end, 0, Duration::ZERO, 1.0).is_none());
        }
        let normalized = Timeline::new(0, 900_000_000, -1, Duration::ZERO, f64::NAN)
            .context("normalized timeline")?;
        assert_eq!(normalized.position_at(normalized.recorded), Duration::ZERO);
        Ok(())
    }

    #[test]
    fn timeline_utc_age_ignores_missing_or_future_timestamps() {
        const UNIX_OFFSET: i64 = 116_444_736_000_000_000;
        let now = UNIX_EPOCH + Duration::from_secs(100);
        assert_eq!(
            timeline_age(UNIX_OFFSET + 970_000_000, now),
            Duration::from_secs(3)
        );
        assert_eq!(
            timeline_age(UNIX_OFFSET + 1_010_000_000, now),
            Duration::ZERO
        );
        assert_eq!(timeline_age(0, now), Duration::ZERO);
    }

    #[test]
    fn progress_visibility_wakes_the_worker_only_when_it_changes() {
        let (wake, inbox) = mpsc::sync_channel(1);
        let (commands, _requests) = mpsc::sync_channel(4);
        let watch = Watch {
            window: Arc::new(AtomicIsize::new(0)),
            state: Arc::new(Mutex::new(None)),
            events: Events {
                wake,
                dirty: Arc::new(AtomicU8::new(0)),
            },
            commands,
            seek: Arc::new(Mutex::new(SeekMailbox::default())),
            progress: Arc::new(AtomicBool::new(false)),
        };
        watch.show_progress(false);
        assert!(inbox.try_recv().is_err());
        watch.show_progress(true);
        assert!(inbox.try_recv().is_ok());
        watch.show_progress(true);
        assert!(inbox.try_recv().is_err());
        watch.show_progress(false);
        assert!(inbox.try_recv().is_ok());
    }

    #[test]
    fn a_position_update_does_not_invalidate_track_content_but_transport_changes_do() {
        let old = Track::test_fixture();
        let mut new = old.clone();
        new.timeline = Timeline::new(0, 2_400_000_000, 840_000_000, Duration::ZERO, 1.0).map(
            |mut timeline| {
                timeline.seek = old.timeline.and_then(|timeline| timeline.seek);
                timeline
            },
        );
        assert!(old.same_content(&new));
        new.playing = false;
        assert!(!old.same_content(&new));
    }

    #[test]
    #[ignore = "Read-only artwork probe of the current Windows media session"]
    fn native_artwork_stream_stays_on_its_apartment_and_fallback_decodes()
    -> windows::core::Result<()> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        let result = (|| {
            use windows::{
                Storage::Streams::{
                    DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
                },
                core::Interface,
            };
            let check_stream = || -> Option<()> {
                let stream = InMemoryRandomAccessStream::new().ok()?;
                let writer =
                    DataWriter::CreateDataWriter(&stream.GetOutputStreamAt(0).ok()?).ok()?;
                writer
                    .WriteBytes(include_bytes!("../../../assets/media-fallback.png"))
                    .ok()?;
                complete(writer.StoreAsync().ok()?)?;
                let reference = RandomAccessStreamReference::CreateFromStream(&stream).ok()?;
                let image = read_artwork(reference.cast().ok()?)?;
                assert!(image.width > 0 && image.width <= 128 && image.width == image.height);
                Some(())
            };
            assert!(
                check_stream().is_some(),
                "Known local thumbnail stream did not decode"
            );
            let fallback = artwork(&Track::default())
                .is_some_and(|image| image.width > 0 && image.width <= 128);
            let Some(manager) = Manager::RequestAsync().ok().and_then(complete) else {
                return fallback;
            };
            if let Ok(session) = manager.GetCurrentSession() {
                let (wake, _inbox) = mpsc::sync_channel(1);
                let events = Events {
                    wake,
                    dirty: Arc::new(AtomicU8::new(0)),
                };
                let mut current = Current::new(session, &events);
                current.update_track();
                current.watch_timeline(true, &events);
                assert!(current.timeline_event.is_some());
                if let Some(track) = current.snapshot(1, true) {
                    if let Some(timeline) = track.timeline {
                        eprintln!(
                            "Native timeline: {} / {} seconds",
                            timeline.position_at(Instant::now()).as_secs(),
                            timeline.duration.as_secs()
                        );
                    } else {
                        eprintln!("Current session does not publish a finite timeline");
                    }
                }
                current.watch_timeline(false, &events);
                assert!(current.timeline_event.is_none());
                if let Some(image) = &current.artwork {
                    assert!(image.width <= 128 && image.height <= 128);
                    eprintln!("Windows media artwork: {}x{}", image.width, image.height);
                } else {
                    eprintln!(
                        "Current session provides no readable artwork; bundled fallback is available"
                    );
                }
            } else {
                eprintln!("No active media session; bundled fallback is available");
            }
            fallback
        })();
        unsafe {
            RoUninitialize();
        }
        assert!(result);
        Ok(())
    }

    #[test]
    #[ignore = "Requires the Windows media session service"]
    fn windows_media_manager_responds_in_mta() -> windows::core::Result<()> {
        // SAFETY: Initialize this test thread's apartment and release it
        // after the manager has been dropped.
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        let manager = Manager::RequestAsync().ok().and_then(complete);
        let connected = manager
            .as_ref()
            .is_some_and(|manager| manager.GetSessions().is_ok());
        drop(manager);
        // SAFETY: Balances this thread's successful initialization.
        unsafe {
            RoUninitialize();
        }
        assert!(connected);
        Ok(())
    }
}
