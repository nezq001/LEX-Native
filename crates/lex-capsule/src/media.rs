use std::{
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Foundation::TypedEventHandler,
    Media::{
        Control::{
            GlobalSystemMediaTransportControlsSession as Session,
            GlobalSystemMediaTransportControlsSessionManager as SessionManager,
            GlobalSystemMediaTransportControlsSessionPlaybackStatus as PlaybackStatus,
        },
        MediaPlaybackAutoRepeatMode,
    },
    Storage::Streams::DataReader,
    Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED},
};

use crate::Update;

pub const MUSIC_ARTWORK_SIDE: i32 = 128;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Track {
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can_toggle: bool,
    pub can_previous: bool,
    pub can_next: bool,
    pub shuffle: Option<bool>,
    pub repeat: Option<MusicRepeat>,
    seek: Option<(i64, i64)>,
    pub source: String,
    pub position: i64,
    pub start: i64,
    pub updated_at: i64,
    pub duration: i64,
}

impl Track {
    pub fn key(&self) -> String {
        format!("{}|{}|{}", self.source, self.title, self.artist)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Music {
    pub source: String,
    pub title: String,
    pub artist: String,
    pub playing: bool,
    pub can_toggle: bool,
    pub can_previous: bool,
    pub can_next: bool,
    pub shuffle: Option<bool>,
    pub repeat: Option<MusicRepeat>,
    pub can_seek: bool,
    pub position: i64,
    pub duration: i64,
    updated_at: i64,
    pub artwork: Option<Arc<[u8]>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MusicRepeat {
    Off,
    Track,
    Queue,
}

impl Music {
    /// Playback position in 100 ns ticks, based on the Windows media timeline.
    pub fn playback_position(&self) -> i64 {
        const FILETIME_EPOCH: i64 = 116_444_736_000_000_000;
        let elapsed = if self.playing && self.updated_at > 0 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|time| i64::try_from(time.as_nanos() / 100).ok())
                .map_or(0, |ticks| {
                    ticks
                        .saturating_add(FILETIME_EPOCH)
                        .saturating_sub(self.updated_at)
                        .max(0)
                })
        } else {
            0
        };
        self.position
            .saturating_add(elapsed)
            .clamp(0, self.duration.max(0))
    }
}

#[derive(Default)]
struct Shared {
    track: Option<Music>,
    commands: Weak<Sender<Control>>,
    notice: Option<&'static str>,
    meter_visible: bool,
    meter_peak: Option<u8>,
}

static SHARED: std::sync::LazyLock<Mutex<Shared>> =
    std::sync::LazyLock::new(|| Mutex::new(Shared::default()));

pub fn current_music() -> Option<Music> {
    SHARED.lock().ok()?.track.clone()
}

pub fn toggle_music() -> bool {
    control_music(Control::Toggle, |track| track.can_toggle)
}

pub fn previous_music() -> bool {
    control_music(Control::Previous, |track| track.can_previous)
}

pub fn next_music() -> bool {
    control_music(Control::Next, |track| track.can_next)
}

pub fn shuffle_music() -> bool {
    control_music(Control::Shuffle, |track| track.shuffle.is_some())
}

pub fn repeat_music() -> bool {
    control_music(Control::Repeat, |track| track.repeat.is_some())
}

pub fn seek_music(fraction: f32) -> bool {
    control_music(Control::Seek(fraction.clamp(0., 1.)), |track| {
        track.can_seek
    })
}

pub fn set_music_meter_visible(visible: bool) {
    let sender = SHARED.lock().ok().and_then(|mut state| {
        if state.meter_visible == visible {
            return None;
        }
        state.meter_visible = visible;
        state.meter_peak = None;
        state.commands.upgrade()
    });
    if let Some(sender) = sender {
        let _ = sender.send(Control::MeterVisibility);
    }
}

pub fn music_meter_peak(source: &str) -> Option<u8> {
    let state = SHARED.lock().ok()?;
    state
        .track
        .as_ref()
        .filter(|track| track.source == source)?;
    state.meter_peak
}

pub fn take_music_notice() -> Option<&'static str> {
    SHARED.lock().ok()?.notice.take()
}

fn control_music(command: Control, available: impl Fn(&Music) -> bool) -> bool {
    let target = SHARED.lock().ok().and_then(|state| {
        let track = state.track.as_ref().filter(|track| available(track))?;
        Some((state.commands.upgrade()?, track.source.clone()))
    });
    target.is_some_and(|(sender, source)| {
        sender
            .send(Control::ForSource(source, Box::new(command)))
            .is_ok()
    })
}

fn report_failure(reported: bool, message: &'static str) {
    if reported {
        if let Ok(mut state) = SHARED.lock() {
            state.notice = Some(message);
        }
    }
}

pub(super) enum Control {
    Previous,
    Toggle,
    Next,
    Seek(f32),
    Volume(f32),
    Shuffle,
    Repeat,
    ForSource(String, Box<Control>),
    Refresh,
    MeterVisibility,
}

pub(super) fn start(updates: Sender<Update>) -> std::io::Result<Arc<Sender<Control>>> {
    let (commands, receiver) = mpsc::channel();
    let commands = Arc::new(commands);
    let listener = Arc::downgrade(&commands);
    thread::Builder::new()
        .name("lex-media-session".into())
        .spawn(move || {
            if unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok() {
                run(updates, receiver, listener);
                unsafe { RoUninitialize() };
            }
        })?;
    if let Ok(mut state) = SHARED.lock() {
        state.commands = Arc::downgrade(&commands);
    }
    Ok(commands)
}

fn wait_command(
    commands: &Receiver<Control>,
    track: Option<&Track>,
    meter: &mut super::volume::Meter,
) -> Result<Control, RecvTimeoutError> {
    let end = Instant::now() + Duration::from_millis(700);
    loop {
        let now = Instant::now();
        let wait = end.saturating_duration_since(now);
        if wait.is_zero() {
            return Err(RecvTimeoutError::Timeout);
        }
        let visible = SHARED.lock().is_ok_and(|state| state.meter_visible);
        let Some(track) = track.filter(|track| visible && track.playing) else {
            *meter = super::volume::Meter::default();
            if let Ok(mut state) = SHARED.lock() {
                state.meter_peak = None;
            }
            return commands.recv_timeout(wait);
        };
        let peak = meter.sample(&track.source, now);
        if let Ok(mut state) = SHARED.lock() {
            if state.meter_visible
                && state
                    .track
                    .as_ref()
                    .is_some_and(|music| music.source == track.source)
            {
                state.meter_peak = peak;
            }
        }
        match commands.recv_timeout(wait.min(meter.interval())) {
            Err(RecvTimeoutError::Timeout) => continue,
            result => return result,
        }
    }
}

fn run(updates: Sender<Update>, commands: Receiver<Control>, listener: Weak<Sender<Control>>) {
    let Ok(manager) = SessionManager::RequestAsync().and_then(|operation| operation.get()) else {
        return;
    };
    use std::sync::atomic::{AtomicBool, Ordering};
    let refresh_pending = Arc::new(AtomicBool::new(false));
    let queued = refresh_pending.clone();
    let notify = move || {
        if let Some(sender) = listener.upgrade() {
            if !queued.swap(true, Ordering::AcqRel) {
                let _ = sender.send(Control::Refresh);
            }
        }
    };
    let on_manager_changed = notify.clone();
    let manager_token = manager
        .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            on_manager_changed();
            Ok(())
        }))
        .ok();
    let mut observed: Option<Session> = None;
    let mut playback_token = None;
    let mut media_token = None;
    let artwork_changed = Arc::new(AtomicBool::new(false));
    let mut previous: Option<Track> = None;
    let mut artwork = None;
    let mut meter = super::volume::Meter::default();
    let mut paused_by_lex: Option<Session> = None;
    let mut observed_pause = false;
    let mut resumed_at = None;
    loop {
        let current = manager.GetCurrentSession().ok();
        if let Some(paused) = paused_by_lex.as_ref() {
            let stopped = paused
                .GetPlaybackInfo()
                .and_then(|info| info.PlaybackStatus())
                .is_ok_and(|state| {
                    matches!(state, PlaybackStatus::Closed | PlaybackStatus::Stopped)
                });
            let source = paused.SourceAppUserModelId().ok();
            let removed = manager.GetSessions().is_ok_and(|sessions| {
                !sessions.into_iter().any(|session| {
                    session == *paused
                        || source.as_ref().is_some_and(|source| {
                            session.SourceAppUserModelId().is_ok_and(|id| id == *source)
                        })
                })
            });
            if stopped || removed {
                paused_by_lex = None;
            }
        }
        // Windows can promote another player when this session pauses.
        let session = paused_by_lex.clone().or_else(|| current.clone());
        if session != observed {
            if let Some(old) = observed.as_ref() {
                if let Some(token) = playback_token.take() {
                    let _ = old.RemovePlaybackInfoChanged(token);
                }
                if let Some(token) = media_token.take() {
                    let _ = old.RemoveMediaPropertiesChanged(token);
                }
            }
            observed.clone_from(&session);
            if let Some(session) = session.as_ref() {
                let on_playback = notify.clone();
                playback_token = session
                    .PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                        on_playback();
                        Ok(())
                    }))
                    .ok();
                let on_media = notify.clone();
                let artwork_changed = artwork_changed.clone();
                media_token = session
                    .MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                        artwork_changed.store(true, Ordering::Release);
                        on_media();
                        Ok(())
                    }))
                    .ok();
            }
        }
        let track = session.as_ref().and_then(read);
        if paused_by_lex.is_some() {
            if let Some(track) = &track {
                if !track.playing {
                    observed_pause = true;
                    resumed_at = None;
                } else if observed_pause {
                    let resumed = resumed_at.get_or_insert_with(Instant::now);
                    if current == paused_by_lex || resumed.elapsed() >= Duration::from_millis(700) {
                        paused_by_lex = None;
                    }
                }
            }
        }
        let refresh_art = artwork_changed.swap(false, Ordering::AcqRel);
        if track != previous || refresh_art {
            let identity = |track: &Track| track.key();
            if refresh_art || track.as_ref().map(identity) != previous.as_ref().map(identity) {
                artwork = session
                    .as_ref()
                    .filter(|_| track.is_some())
                    .and_then(read_artwork);
            }
            if updates.send(Update::Track(track.clone())).is_err() {
                break;
            }
            if let Ok(mut state) = SHARED.lock() {
                if track.as_ref().map(|track| &track.source)
                    != state.track.as_ref().map(|track| &track.source)
                {
                    state.meter_peak = None;
                }
                state.track = track.as_ref().map(|track| Music {
                    source: track.source.clone(),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    playing: track.playing,
                    can_toggle: track.can_toggle,
                    can_previous: track.can_previous,
                    can_next: track.can_next,
                    shuffle: track.shuffle,
                    repeat: track.repeat,
                    can_seek: track.seek.is_some(),
                    position: track.position,
                    duration: track.duration,
                    updated_at: track.updated_at,
                    artwork: artwork.clone(),
                });
            }
            previous = track;
        }
        match wait_command(&commands, previous.as_ref(), &mut meter) {
            Ok(Control::Refresh) => refresh_pending.store(false, Ordering::Release),
            Ok(Control::MeterVisibility) => {}
            Ok(command) => {
                let (command, reported) = match command {
                    Control::ForSource(source, command) => {
                        if previous.as_ref().is_none_or(|track| track.source != source) {
                            report_failure(true, "Активный плеер изменился");
                            continue;
                        }
                        (*command, true)
                    }
                    command => (command, false),
                };
                if let Control::Volume(delta) = command {
                    let level = previous
                        .as_ref()
                        .and_then(|track| super::volume::adjust(&track.source, delta).ok());
                    if level.is_none() {
                        report_failure(reported, "Аудиосессия плеера недоступна");
                    }
                    if !reported && updates.send(Update::Volume(level)).is_err() {
                        break;
                    }
                    continue;
                }
                let Some((session, track)) = session.zip(previous.as_ref()) else {
                    continue;
                };
                let operation = match command {
                    Control::Previous if track.can_previous => session.TrySkipPreviousAsync(),
                    Control::Toggle => {
                        match toggle_session(&session) {
                            Some(true) => {
                                paused_by_lex = Some(session);
                                observed_pause = false;
                                resumed_at = None;
                            }
                            Some(false) => {}
                            None => report_failure(reported, "Плеер отклонил команду"),
                        }
                        continue;
                    }
                    Control::Next if track.can_next => session.TrySkipNextAsync(),
                    Control::Seek(fraction) => {
                        let Some((min, max)) = track.seek else {
                            continue;
                        };
                        let wanted = track.start.saturating_add(
                            (track.duration as f64 * f64::from(fraction.clamp(0., 1.))) as i64,
                        );
                        session.TryChangePlaybackPositionAsync(wanted.clamp(min, max))
                    }
                    Control::Shuffle => {
                        let Some(shuffle) = track.shuffle else {
                            continue;
                        };
                        session.TryChangeShuffleActiveAsync(!shuffle)
                    }
                    Control::Repeat => {
                        let Some(repeat) = track.repeat else { continue };
                        session.TryChangeAutoRepeatModeAsync(match repeat {
                            MusicRepeat::Off => MediaPlaybackAutoRepeatMode::List,
                            MusicRepeat::Queue => MediaPlaybackAutoRepeatMode::Track,
                            MusicRepeat::Track => MediaPlaybackAutoRepeatMode::None,
                        })
                    }
                    _ => continue,
                };
                if !operation
                    .and_then(|operation| operation.get())
                    .unwrap_or(false)
                {
                    report_failure(reported, "Плеер отклонил команду");
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some(session) = observed {
        if let Some(token) = playback_token {
            let _ = session.RemovePlaybackInfoChanged(token);
        }
        if let Some(token) = media_token {
            let _ = session.RemoveMediaPropertiesChanged(token);
        }
    }
    if let Some(token) = manager_token {
        let _ = manager.RemoveCurrentSessionChanged(token);
    }
    if let Ok(mut state) = SHARED.lock() {
        state.track = None;
    }
}

// Some(true) means an accepted pause, Some(false) an accepted resume.
fn toggle_session(session: &Session) -> Option<bool> {
    let info = session.GetPlaybackInfo().ok()?;
    let controls = info.Controls().ok()?;
    let pausing = match info.PlaybackStatus().ok()? {
        PlaybackStatus::Playing => true,
        PlaybackStatus::Paused => false,
        _ => return None,
    };
    let explicit = if pausing && controls.IsPauseEnabled().unwrap_or(false) {
        session.TryPauseAsync().ok()
    } else if !pausing && controls.IsPlayEnabled().unwrap_or(false) {
        session.TryPlayAsync().ok()
    } else {
        None
    };
    let accepted = explicit.is_some_and(|operation| operation.get().unwrap_or(false))
        || (controls.IsPlayPauseToggleEnabled().unwrap_or(false)
            && session
                .TryTogglePlayPauseAsync()
                .and_then(|operation| operation.get())
                .unwrap_or(false));
    accepted.then_some(pausing)
}

fn read_artwork(session: &Session) -> Option<Arc<[u8]>> {
    let properties = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
    let stream = properties
        .Thumbnail()
        .ok()?
        .OpenReadAsync()
        .ok()?
        .get()
        .ok()?;
    let size = u32::try_from(stream.Size().ok()?).ok()?;
    if !(1..=1024 * 1024).contains(&size) {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0).ok()?).ok()?;
    if reader.LoadAsync(size).ok()?.get().ok()? != size {
        return None;
    }
    let mut bytes = vec![0; size as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    let mut image = image::io::Reader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::io::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    image.limits(limits);
    let mut pixels = image
        .decode()
        .ok()?
        .resize_to_fill(
            MUSIC_ARTWORK_SIDE as u32,
            MUSIC_ARTWORK_SIDE as u32,
            image::imageops::FilterType::Triangle,
        )
        .into_rgba8()
        .into_raw();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Some(pixels.into())
}

fn read(session: &Session) -> Option<Track> {
    let info = session.GetPlaybackInfo().ok()?;
    let state = info.PlaybackStatus().ok()?;
    let controls = info.Controls().ok();
    let can_toggle = controls.as_ref().is_some_and(|value| {
        value.IsPlayPauseToggleEnabled().unwrap_or(false)
            || match state {
                PlaybackStatus::Playing => value.IsPauseEnabled().unwrap_or(false),
                PlaybackStatus::Paused => value.IsPlayEnabled().unwrap_or(false),
                _ => false,
            }
    });
    let can_previous = controls
        .as_ref()
        .and_then(|value| value.IsPreviousEnabled().ok())
        .unwrap_or(false);
    let can_next = controls
        .as_ref()
        .and_then(|value| value.IsNextEnabled().ok())
        .unwrap_or(false);
    if state != PlaybackStatus::Playing && state != PlaybackStatus::Paused {
        return None;
    }
    let properties = session
        .TryGetMediaPropertiesAsync()
        .and_then(|request| request.get())
        .ok();
    let title = properties
        .as_ref()
        .and_then(|properties| properties.Title().ok())
        .map(|title| title.to_string_lossy())
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| "Медиасессия Windows".to_owned());
    let artist = properties
        .and_then(|properties| properties.Artist().ok())
        .map(|artist| artist.to_string_lossy())
        .unwrap_or_default();
    let shuffle = controls
        .as_ref()
        .is_some_and(|controls| controls.IsShuffleEnabled().unwrap_or(false))
        .then(|| info.IsShuffleActive().ok()?.Value().ok())
        .flatten();
    let repeat = controls
        .as_ref()
        .is_some_and(|controls| controls.IsRepeatEnabled().unwrap_or(false))
        .then(|| match info.AutoRepeatMode().ok()?.Value().ok()? {
            MediaPlaybackAutoRepeatMode::None => Some(MusicRepeat::Off),
            MediaPlaybackAutoRepeatMode::Track => Some(MusicRepeat::Track),
            MediaPlaybackAutoRepeatMode::List => Some(MusicRepeat::Queue),
            _ => None,
        })
        .flatten();
    let (position, start, end, updated_at, min_seek, max_seek) = session
        .GetTimelineProperties()
        .ok()
        .and_then(|timeline| {
            Some((
                timeline.Position().ok()?.Duration,
                timeline.StartTime().ok()?.Duration,
                timeline.EndTime().ok()?.Duration,
                timeline.LastUpdatedTime().ok()?.UniversalTime,
                timeline.MinSeekTime().map_or(0, |time| time.Duration),
                timeline.MaxSeekTime().map_or(0, |time| time.Duration),
            ))
        })
        .unwrap_or_default();
    Some(Track {
        source: session.SourceAppUserModelId().ok()?.to_string_lossy(),
        position: position.saturating_sub(start),
        start,
        updated_at,
        duration: end.saturating_sub(start),
        title,
        artist,
        can_toggle,
        can_previous,
        can_next,
        shuffle,
        repeat,
        seek: (end > start
            && max_seek > min_seek
            && controls
                .is_some_and(|controls| controls.IsPlaybackPositionEnabled().unwrap_or(false)))
        .then_some((min_seek, max_seek)),
        playing: state == PlaybackStatus::Playing,
    })
}
