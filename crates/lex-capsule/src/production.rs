mod benchmark;

pub(super) use benchmark::run as run_benchmark;

use std::time::{Duration, Instant};

use crate::{
    design::{CapsulePlatform, ProductionCapsule},
    feedback::Feedback,
    lyrics::{self, Reply as LyricsReply},
    media::{self, Control, Track},
    monitors,
    motion::{
        ease, elapsed, Caption, Spring, Tween, FAST, NORMAL, POINTER_ENTER, POINTER_LEAVE, PRESS,
    },
    text_motion::{prompt_height, AnswerReveal, Correction, PROMPT_SPRING},
    win::ControlKey,
    Layout, Monitor, Overlay, SceneResult, SurfaceSubmission, Update, VoiceState, FRAME,
};
use slint::{
    platform::software_renderer::PremultipliedRgbaColor,
    platform::{
        self,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
    ComponentHandle,
};
use std::{
    rc::Rc,
    sync::mpsc::{Receiver, RecvTimeoutError, Sender},
};
use windows::Win32::Foundation::HWND;

const SIZE: (u32, u32) = (560, 164);
const BODY_TOP: f32 = 10.;
const CURTAIN_LINGER: Duration = Duration::from_millis(230);
const CURTAIN_HOVER_DEPTH: f32 = 9.;
const MAX_TEXT_CARD_HEIGHT: f32 = 65.;
const MAX_ANSWER_HEIGHT: f32 = 180.;
const ANSWER_LINGER: Duration = Duration::from_secs(12);

fn answer_height(content: f32, speaking: bool) -> f32 {
    content.clamp(
        32.,
        if speaking {
            MAX_TEXT_CARD_HEIGHT
        } else {
            MAX_ANSWER_HEIGHT
        },
    )
}
const NOTICE_HEIGHT_WITH_GAP: f32 = 37.;
const CANCEL_SIZE: f32 = 24.;
const BLINK_TIME: Duration = Duration::from_millis(150);
const EYE_REACTION_TIME: Duration = Duration::from_millis(200);
const EYE_GAZE_X: f32 = 3.;
const EYE_GAZE_Y: f32 = 1.5;
const SCAN_TIME: Duration = Duration::from_millis(360);
const LEVEL_TIMEOUT: Duration = Duration::from_millis(200);
const THINKING_PERIOD: f32 = 1.8;
const TOOLTIP_DELAY: Duration = Duration::from_millis(420);

const CONTROL_LABELS: [&str; 6] = [
    "Голосовая команда",
    "Диктовка",
    "Написание текста",
    "Инструменты",
    "Отменить",
    "Свернуть",
];

fn voice_active(state: VoiceState) -> bool {
    matches!(
        state,
        VoiceState::Wake
            | VoiceState::Listening
            | VoiceState::Recognizing
            | VoiceState::Thinking
            | VoiceState::Speaking
            | VoiceState::Executing
    )
}

fn show_curtain(fullscreen: bool, voice_active: bool, pointer_revealed: bool) -> bool {
    fullscreen && !voice_active && !pointer_revealed
}

struct KeyboardSession {
    previous: HWND,
    control: i32,
}

#[derive(Clone, Copy, PartialEq)]
struct Pose {
    width: f32,
    height: f32,
    morph: f32,
    minimal: f32,
    content: f32,
    music: f32,
    hover_light: f32,
}

impl Pose {
    const IDLE: Self = Self {
        width: crate::face::IDLE.width,
        height: crate::face::IDLE.height,
        morph: 0.,
        minimal: 0.,
        content: 0.,
        music: 0.,
        hover_light: 0.,
    };
    const MINIMAL: Self = Self {
        width: 48.,
        height: 4.,
        minimal: 1.,
        ..Self::IDLE
    };

    const HOVER: Self = Self {
        morph: 1.,
        hover_light: 1.,
        ..Self::IDLE
    };
    const ACTIVE: Self = Self {
        width: 126.,
        height: 40.,
        morph: 1.,
        content: 1.,
        ..Self::IDLE
    };
    const EXPANDED: Self = Self::ACTIVE;

    const MUSIC: Self = Self {
        width: 304.,
        height: 90.,
        music: 1.,
        ..Self::HOVER
    };

    const LYRICS: Self = Self {
        width: 480.,
        height: 140.,
        ..Self::MUSIC
    };

    fn top(self) -> f32 {
        BODY_TOP * (1. - self.minimal)
    }

    fn face_y(self) -> f32 {
        self.height * (0.5 - 0.06 * self.content) + self.top()
    }

    fn cancel_origin(self) -> (f32, f32) {
        (
            self.width / 2. - 27.,
            self.height + self.top() - CANCEL_SIZE,
        )
    }

    fn control_at(self, x: f32, y: f32, show_modes: bool, can_cancel: bool) -> i32 {
        if show_modes {
            let bottom = self.height + self.top();
            if (-40. ..40.).contains(&x) && (bottom - 15. ..bottom + 1.).contains(&y) {
                return ((x + 40.) / 20.) as i32;
            }
        } else if can_cancel {
            let (left, top) = self.cancel_origin();
            if (left..left + CANCEL_SIZE).contains(&x)
                && (top..top + CANCEL_SIZE).contains(&y)
                && Body::new(self).contains(x, y)
            {
                return 4;
            }
        }
        -1
    }

    fn mix(self, other: Self, t: f32) -> Self {
        let at = |a, b| a + (b - a) * t;
        Self {
            width: at(self.width, other.width),
            height: at(self.height, other.height),
            morph: at(self.morph, other.morph),
            minimal: at(self.minimal, other.minimal),
            content: at(self.content, other.content),
            music: at(self.music, other.music),
            hover_light: at(self.hover_light, other.hover_light),
        }
    }
}

// Morph Island keeps geometry in motion when a new state arrives.
struct Morph {
    origin: Pose,
    target: Pose,
    start: Instant,
    duration: Duration,
    last_frame: Instant,
    width: Spring,
    height: Spring,
}

impl Morph {
    fn new(now: Instant) -> Self {
        Self {
            origin: Pose::IDLE,
            target: Pose::IDLE,
            start: now,
            duration: Duration::ZERO,
            last_frame: now,
            width: Spring::new(Pose::IDLE.width, 380., 24.),
            height: Spring::new(Pose::IDLE.height, 300., 22.),
        }
    }

    fn sample(&self, now: Instant) -> Pose {
        let mut pose = if self.blending(now) {
            let t = now.saturating_duration_since(self.start).as_secs_f32()
                / self.duration.as_secs_f32();
            self.origin.mix(self.target, ease(t))
        } else {
            self.target
        };
        // Constrain the sprung contour to the preallocated overlay and use
        // its actual clamped size for both rendering and hit testing.
        pose.width = self
            .width
            .value
            .clamp(Pose::MINIMAL.width, Pose::LYRICS.width);
        pose.height = self
            .height
            .value
            .clamp(Pose::MINIMAL.height, Pose::LYRICS.height);
        pose
    }

    fn blending(&self, now: Instant) -> bool {
        self.origin != self.target && now.saturating_duration_since(self.start) < self.duration
    }

    fn running(&self, now: Instant) -> bool {
        self.blending(now) || self.width.running() || self.height.running()
    }

    fn advance(&mut self, now: Instant, reduced: bool) {
        let dt = elapsed(now, &mut self.last_frame);
        self.width.advance(dt, reduced);
        self.height.advance(dt, reduced);
    }

    fn retarget(&mut self, target: Pose, now: Instant, reduced: bool) {
        if self.target != target {
            self.origin = self.sample(now);
            self.target = target;
            self.start = now;
            self.duration = if reduced {
                Duration::ZERO
            } else if target == Pose::HOVER {
                POINTER_ENTER
            } else if matches!(target, Pose::IDLE | Pose::MINIMAL) && self.origin.hover_light > 0. {
                POINTER_LEAVE
            } else if target.minimal == 1. || target == Pose::IDLE {
                FAST
            } else {
                NORMAL
            };
            self.width.aim(target.width);
            self.height.aim(target.height);
        }
        if reduced {
            self.duration = Duration::ZERO;
            self.advance(now, true);
        }
    }
}

pub(super) struct ProductionScene {
    window: Rc<MinimalSoftwareWindow>,
    capsule: ProductionCapsule,
    overlay: Overlay,
    monitor: Monitor,
    startup_monitor: Monitor,
    display: String,
    display_dirty: bool,
    layout: Layout,
    render_dpi_override: Option<u32>,
    reduced: bool,
    interactive: bool,
    state: VoiceState,
    morph: Morph,
    feedback: Feedback,
    caption: Caption,
    transcript: String,
    transcript_until: Option<Instant>,
    transcript_fade: Tween,
    prompt_size: Spring,
    correction: Option<Correction>,
    answer: String,
    answer_until: Option<Instant>,
    word_started: Option<Instant>,
    answer_reveal: AnswerReveal,
    text_frame: Instant,
    pose: Option<Pose>,
    hover: bool,
    keyboard: Option<KeyboardSession>,
    pending_control: Option<(i32, HWND, Instant)>,
    hovered_control: i32,
    hover_since: Instant,
    cancel_opacity: Tween,
    pressure: Tween,
    pressure_value: f32,
    eyes: Eyes,
    collapsed: bool,
    actions: Option<Sender<crate::CapsuleAction>>,
    mic: Level,
    playback: Level,
    scan: ScanGlow,
    state_started: Instant,
    next_poll: Instant,
    status: String,
    media: Option<std::sync::Arc<Sender<Control>>>,
    track: Option<Track>,
    show_music: bool,
    music_updates: Option<Sender<Update>>,
    show_lyrics: bool,
    words: Option<LyricsReply>,
    volume: Option<(Option<u8>, Instant)>,
    track_observed: Instant,
    progress: f32,
    fullscreen: bool,
    curtain_until: Option<Instant>,
    #[cfg(test)]
    pointer_override: Option<windows::Win32::Foundation::POINT>,
    meter: Option<crate::spectrum::Meter>,
    visualizer: bool,
}

impl ProductionScene {
    pub(super) fn new(reduced: bool) -> SceneResult<Self> {
        let monitor = monitors()?.first().ok_or("no monitor")?.foreground();
        // Exercises the production renderer and hit testing without changing display settings.
        let render_dpi_override = std::env::var("LEX_CAPSULE_TEST_DPI")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|dpi| (96..=192).contains(dpi));
        Self::on_monitor(monitor, render_dpi_override, reduced, true)
    }

    fn on_monitor(
        monitor: Monitor,
        render_dpi_override: Option<u32>,
        reduced: bool,
        interactive: bool,
    ) -> SceneResult<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(CapsulePlatform(window.clone())))?;
        let capsule = ProductionCapsule::new()?;
        capsule.set_idle_eye_width(crate::face::IDLE.eye_width);
        capsule.set_idle_eye_height(crate::face::IDLE.eye_height);
        capsule.set_idle_eye_offset(crate::face::IDLE.eye_offset);
        crate::typography::apply_capsule_tokens(&capsule);
        let reduced = reduced || Overlay::reduced_motion();
        capsule.set_reduced_motion(reduced);
        capsule.show()?;
        let overlay = Overlay::new(monitor)?;
        let layout = Layout::new(&overlay, monitor, render_dpi_override, &window, SIZE)?;
        let now = Instant::now();
        let mut scene = Self {
            window,
            capsule,
            overlay,
            monitor,
            startup_monitor: monitor,
            display: String::new(),
            display_dirty: false,
            layout,
            render_dpi_override,
            reduced,
            interactive,
            state: VoiceState::Idle,
            feedback: Feedback::default(),
            caption: Caption::new(now),
            transcript: String::new(),
            transcript_until: None,
            transcript_fade: Tween::new(now),
            prompt_size: Spring::new(0., PROMPT_SPRING.0, PROMPT_SPRING.1),
            correction: None,
            answer: String::new(),
            answer_until: None,
            word_started: None,
            answer_reveal: AnswerReveal::new(),
            text_frame: now,
            pose: None,
            morph: Morph::new(now),
            hover: false,
            keyboard: None,
            pending_control: None,
            hovered_control: -1,
            hover_since: now,
            cancel_opacity: Tween::new(now),
            pressure: Tween::new(now),
            pressure_value: 0.,
            eyes: Eyes::new(now),
            collapsed: false,
            actions: None,
            mic: Level::default(),
            playback: Level::default(),
            scan: ScanGlow::default(),
            state_started: now,
            next_poll: now,
            status: String::new(),
            media: None,
            track: None,
            show_music: false,
            music_updates: None,
            show_lyrics: false,
            words: None,
            volume: None,
            track_observed: now,
            progress: 0.,
            fullscreen: false,
            curtain_until: None,
            #[cfg(test)]
            pointer_override: None,
            meter: None,
            visualizer: true,
        };
        scene.update(now);
        scene.draw(now, None)?;
        scene.overlay.show();
        if interactive {
            scene.overlay.register_controls_shortcut();
        }
        Ok(scene)
    }

    pub(super) fn follow(
        &mut self,
        updates: Receiver<Update>,
        media_updates: Sender<Update>,
        actions: Sender<crate::CapsuleAction>,
    ) -> SceneResult<()> {
        self.music_updates = Some(media_updates.clone());
        self.media = media::start(media_updates).ok();
        self.actions = Some(actions);
        while Overlay::dispatch_messages() {
            let now = Instant::now();
            let display_changed = Overlay::display_changed();
            if display_changed || self.display_dirty || now >= self.next_poll {
                let refresh = display_changed || self.display_dirty;
                self.display_dirty = false;
                let current = if self.display == "active" {
                    let fallback = if refresh {
                        self.monitor.current()?.unwrap_or(self.monitor)
                    } else {
                        self.monitor
                    };
                    fallback.foreground()
                } else if refresh && self.display.is_empty() {
                    self.startup_monitor.current()?.unwrap_or(self.monitor)
                } else if refresh {
                    let screens = monitors()?;
                    screens
                        .iter()
                        .find(|m| m.device_name().as_deref() == Some(self.display.as_str()))
                        .or_else(|| screens.first())
                        .copied()
                        .unwrap_or(self.monitor)
                } else {
                    self.monitor
                };
                let moved = !current.same_display(self.monitor);
                if display_changed || moved {
                    let dpi = current.effective_dpi().unwrap_or(self.layout.windows_dpi);
                    let dpi_changed = dpi != self.layout.windows_dpi;
                    let render_dpi = self.render_dpi_override.unwrap_or(dpi);
                    if render_dpi != self.layout.render_dpi {
                        self.layout = Layout::at_dpi(
                            current,
                            dpi,
                            self.render_dpi_override,
                            &self.window,
                            SIZE,
                        )?;
                    } else if moved {
                        self.layout.move_to(current, &self.window);
                    }
                    if moved || dpi_changed {
                        self.curtain_until = None;
                        self.overlay.clear_pointer();
                    }
                    self.layout.windows_dpi = dpi;
                    self.next_poll = now;
                }
                self.monitor = current;
            }
            self.update(now);
            self.draw(now, None)?;
            if !self.wait_for_updates(&updates, now, self.frame_pause(now)) {
                break;
            }
        }
        self.leave_keyboard();
        Ok(())
    }

    fn draw(
        &mut self,
        now: Instant,
        submission: Option<&mut Option<SurfaceSubmission>>,
    ) -> SceneResult<bool> {
        // Keep the small idle surface. Allocate the taller one once per long answer.
        let height = if self.capsule.get_answer_visible()
            && self.state != VoiceState::Speaking
            && self.capsule.get_answer_content_height() > MAX_TEXT_CARD_HEIGHT
        {
            SIZE.1 + (MAX_ANSWER_HEIGHT - MAX_TEXT_CARD_HEIGHT) as u32
        } else {
            SIZE.1
        };
        let dpi = self.layout.render_dpi;
        if self.layout.height != (height as f32 * (dpi as f32 / 96.)).round() as u32 {
            self.layout = Layout::at_dpi(
                self.monitor,
                self.layout.windows_dpi,
                Some(dpi),
                &self.window,
                (SIZE.0, height),
            )?;
        }
        self.layout.draw(
            &self.window,
            &self.overlay,
            Self::render_body(
                self.pose,
                self.pressure_value,
                self.track.as_ref(),
                self.show_lyrics.then_some(self.words.as_ref()),
                self.position(now),
                self.volume.map(|(value, _)| value),
            )
            .map(|mut frame| {
                frame.body.thinking = self.capsule.get_thinking();
                if let Some(start) = self
                    .word_started
                    .filter(|_| self.capsule.get_answer_visible())
                {
                    frame.entering = Some(EnteringWord {
                        elapsed: now.saturating_duration_since(start),
                        width: self.capsule.get_entering_width(),
                        height: self.capsule.get_entering_height(),
                        bottom: self.capsule.get_transcript_y()
                            + self.capsule.get_answer_content_height()
                            - self.capsule.get_answer_scroll()
                            - 7.,
                    });
                }
                frame
            }),
            submission,
        )
    }

    fn frame_pause(&self, now: Instant) -> Duration {
        if self.morph.running(now)
            || self.cancel_opacity.running(now)
            || self.pressure.running(now)
            || self.eyes.running()
            || self.caption.running(now)
            || self.transcript_fade.running(now)
            || self.prompt_size.running()
            || self.correction.is_some()
            || self.answer_reveal.running()
            || self.word_started.is_some()
            || self.window.has_active_animations()
            || !self.reduced
                && self.morph.target != Pose::MINIMAL
                && (self.mic.filtered != 0.
                    || self.playback.filtered != 0.
                    || self.capsule.get_thinking() >= 0.
                    || self.scan.opacity > 0.
                    || self.state == VoiceState::Recognizing
                        && now.saturating_duration_since(self.state_started) < SCAN_TIME)
        {
            FRAME
        } else if self.state == VoiceState::Idle && !self.hover {
            Duration::from_millis(48)
        } else {
            Duration::from_millis(32)
        }
    }

    fn wait_for_updates(
        &mut self,
        updates: &Receiver<Update>,
        now: Instant,
        pause: Duration,
    ) -> bool {
        let mut deadline = now + pause;
        loop {
            match updates.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Update::Exit) | Err(RecvTimeoutError::Disconnected) => return false,
                Err(RecvTimeoutError::Timeout) => return true,
                Ok(update @ (Update::Audio(_) | Update::PlaybackLevel(_))) => {
                    let active = matches!(
                        (&update, self.state),
                        (Update::Audio(level), VoiceState::Listening)
                            | (Update::PlaybackLevel(level), VoiceState::Speaking)
                            if *level > 0.
                    );
                    self.receive(update);
                    if active && self.morph.target != Pose::MINIMAL {
                        deadline = deadline.min(now + FRAME);
                    }
                    // A continuously ready audio queue must not defer the next frame.
                    if Instant::now() >= deadline {
                        return true;
                    }
                }
                Ok(update) => {
                    self.receive(update);
                    for update in updates.try_iter().take(24) {
                        if matches!(update, Update::Exit) {
                            return false;
                        }
                        self.receive(update);
                    }
                    return true;
                }
            }
        }
    }

    fn render_body<'a>(
        pose: Option<Pose>,
        pressure: f32,
        track: Option<&'a Track>,
        lyrics: Option<Option<&'a LyricsReply>>,
        position: i64,
        volume: Option<Option<u8>>,
    ) -> Option<Frame<'a>> {
        pose.map(|pose| Frame {
            body: Body::with_pressure(pose, pressure),
            entering: None,
            track,
            lyrics,
            position,
            volume,
            pose,
        })
    }

    fn clear_answer(&mut self) {
        self.answer.clear();
        self.word_started = None;
        self.answer_until = None;
        self.capsule.set_answer_scroll(0.);
    }

    fn clear_cancelled_transcript(&mut self, now: Instant) {
        self.transcript.clear();
        self.transcript_until = None;
        self.correction = None;
        self.transcript_fade.retarget(false, now, Duration::ZERO);
    }

    fn update_text(&mut self, now: Instant) {
        let dt = elapsed(now, &mut self.text_frame);
        if self.transcript_until.is_some_and(|until| now >= until) {
            self.transcript.clear();
            self.transcript_until = None;
        }
        if self.answer_until.is_some_and(|until| now >= until) {
            self.clear_answer();
        }
        if let Some(start) = self.word_started {
            if self.state != VoiceState::Speaking
                || self.reduced
                || now.saturating_duration_since(start) >= crate::motion::WORD_ENTRANCE
            {
                self.word_started = None;
            }
            self.window.request_redraw();
        }
        let answer = !self.collapsed && !self.answer.is_empty();
        let thinking = !self.collapsed && self.state == VoiceState::Thinking;
        if answer && self.capsule.get_answer_text().as_str() != self.answer {
            self.capsule.set_answer_text(self.answer.as_str().into());
        }
        let content = self.capsule.get_answer_content_height();
        let speaking = self.state == VoiceState::Speaking;
        let height = answer_height(content, speaking);
        self.answer_reveal.update(
            thinking,
            answer.then_some(height),
            now,
            dt,
            self.reduced || (answer && self.state == VoiceState::Speaking),
        );
        self.capsule
            .set_answer_width(self.answer_reveal.width.value.clamp(64., 356.));
        let viewport = self.answer_reveal.height.value.clamp(32., height);
        self.capsule.set_answer_height(viewport);
        if answer && (speaking || self.capsule.get_answer_scroll() + viewport > content) {
            self.capsule.set_answer_scroll((content - viewport).max(0.));
        }
        self.capsule.set_answer_opacity(if answer {
            self.answer_reveal.text.value.clamp(0., 1.)
        } else {
            0.
        });
        self.capsule.set_answer_visible(answer);

        let show = !self.collapsed && !self.transcript.is_empty() && !answer;
        if show && self.capsule.get_transcript_text().as_str() != self.transcript {
            self.capsule
                .set_transcript_text(self.transcript.as_str().into());
        }
        let duration = if self.reduced || answer {
            Duration::ZERO
        } else if show {
            POINTER_ENTER
        } else {
            POINTER_LEAVE
        };
        self.transcript_fade.retarget(show, now, duration);
        let opacity = self.transcript_fade.sample(now);
        // Keep the text's layout stable until the outgoing card is fully transparent.
        if show {
            self.prompt_size.aim(prompt_height(&self.transcript));
            self.prompt_size.advance(dt, self.reduced);
        } else if opacity == 0. {
            self.prompt_size.aim(0.);
            self.prompt_size.advance(dt, true);
            if !self.capsule.get_transcript_text().is_empty() {
                self.capsule.set_transcript_text("".into());
            }
        }
        self.capsule
            .set_transcript_height(self.prompt_size.value.clamp(0., MAX_TEXT_CARD_HEIGHT));
        self.capsule.set_transcript_opacity(opacity);

        let change = self
            .correction
            .as_mut()
            .and_then(|change| change.update(now, dt, self.reduced));
        let active = show && change.is_some();
        self.capsule.set_correction_active(active);
        if let Some((drop, old_opacity, land, new_opacity)) = change.filter(|_| active) {
            self.capsule.set_correction_drop(drop);
            self.capsule.set_correction_old_opacity(old_opacity);
            self.capsule.set_correction_land(land);
            self.capsule.set_correction_new_opacity(new_opacity);
        } else {
            self.correction = None;
        }
    }

    fn receive(&mut self, update: Update) {
        let now = Instant::now();
        match update {
            Update::State(state) => {
                self.feedback.state_changed(state);
                match state {
                    VoiceState::Idle if !self.answer.is_empty() => {
                        self.capsule.set_answer_scroll(0.);
                        self.answer_until = Some(now + ANSWER_LINGER);
                    }
                    VoiceState::Idle | VoiceState::Speaking => {}
                    VoiceState::Thinking if state == self.state => {}
                    _ => self.clear_answer(),
                }
                let recording = matches!(
                    state,
                    VoiceState::Wake | VoiceState::Listening | VoiceState::Recognizing
                );
                let clear_final = matches!(
                    state,
                    VoiceState::Wake | VoiceState::Listening | VoiceState::Error
                );
                if state == VoiceState::Cancelled {
                    self.scan = ScanGlow::default();
                    self.clear_cancelled_transcript(now);
                } else if clear_final && self.transcript_until.is_some()
                    || !recording && self.transcript_until.is_none()
                {
                    self.transcript.clear();
                    self.transcript_until = None;
                }
                if state == VoiceState::Idle || voice_active(state) {
                    self.collapsed = false;
                }
                if state != self.state {
                    let height = match state {
                        VoiceState::Wake | VoiceState::Listening => 1.3,
                        VoiceState::Recognizing | VoiceState::Cancelled => 0.35,
                        VoiceState::Thinking | VoiceState::Executing => 0.75,
                        VoiceState::Speaking | VoiceState::Success => 1.2,
                        VoiceState::Error => 0.55,
                        VoiceState::Idle => 1.,
                    };
                    self.eyes.react(now, height);
                    self.state = state;
                    self.state_started = now;
                    self.mic = Level::default();
                    self.playback = Level::default();
                }
            }
            Update::Audio(level) => {
                if self.state == VoiceState::Listening {
                    self.mic.set(level, now);
                }
            }
            Update::PlaybackLevel(level) => {
                if self.state == VoiceState::Speaking {
                    self.playback.set(level, now);
                }
            }
            // A spoken command already has a full-size answer. Repeating it
            // as a compact notice would change type size and move the card.
            Update::Result(VoiceState::Success, text)
                if self.answer_until.is_some()
                    && !self.answer.is_empty()
                    && self.answer.split_whitespace().eq(text.split_whitespace()) =>
            {
                self.eyes.react(now, 1.2);
            }
            Update::Result(state, text) if !text.is_empty() => {
                if state == VoiceState::Cancelled {
                    self.stop_voice_indicator(now);
                }
                self.feedback.result(state, &text, now);
                self.eyes.react(
                    now,
                    if state == VoiceState::Cancelled {
                        0.35
                    } else {
                        1.2
                    },
                );
                if state == VoiceState::Idle && !self.answer.is_empty() {
                    self.answer_until = Some(now + ANSWER_LINGER);
                } else {
                    self.clear_answer();
                }
                self.window.request_redraw();
            }
            Update::Warning(text) => {
                self.feedback.warn(&text, now);
                self.eyes.react(now, 0.55);
                self.collapsed = false;
                self.window.request_redraw();
            }
            Update::Transcript(text) => {
                self.transcript = text;
                self.transcript_until = None;
                self.correction = None;
            }
            Update::FinalTranscript(text) => {
                self.correction = Correction::new(&self.transcript, &text, now);
                if let Some(change) = &self.correction {
                    self.capsule
                        .set_correction_before(change.before.as_str().into());
                    self.capsule
                        .set_correction_prefix(change.prefix.as_str().into());
                    self.capsule
                        .set_correction_after(change.after.as_str().into());
                    self.capsule
                        .set_correction_suffix(change.suffix.as_str().into());
                }
                self.transcript = text;
                self.transcript_until = Some(now + Duration::from_secs(3));
            }
            Update::Answer(text) if !text.trim().is_empty() && text != self.answer => {
                self.word_started = None;
                if self.state == VoiceState::Speaking && !self.reduced {
                    if let Some(word) = text.split_whitespace().next_back() {
                        self.capsule.set_entering_word(word.into());
                        self.word_started = Some(now);
                    }
                }
                self.answer = text;
            }
            Update::Answer(_) => {}
            Update::Visualizer(enabled) => self.visualizer = enabled,
            Update::Display(device) => {
                self.display = device;
                self.display_dirty = true;
            }
            Update::Result(..) | Update::Exit => {}
            Update::Track(track) => {
                if self.track.as_ref().map(Track::key) != track.as_ref().map(Track::key) {
                    self.words = None;
                    self.show_lyrics = false;
                }
                self.track_observed = now;
                self.track = track;
                self.window.request_redraw();
            }
            Update::Lyrics(key, lyrics) => {
                if self.track.as_ref().is_some_and(|track| track.key() == key) {
                    self.words = Some(lyrics);
                    self.window.request_redraw();
                }
            }
            Update::Volume(level) => {
                self.volume = Some((level, now + Duration::from_secs(3)));
                self.window.request_redraw();
            }
        }
    }

    fn position(&self, now: Instant) -> i64 {
        self.track.as_ref().map_or(0, |track| {
            let elapsed = if track.playing {
                if track.updated_at > 0 {
                    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                        Ok(time) => (time.as_nanos() as i64 / 100 + 116_444_736_000_000_000)
                            .saturating_sub(track.updated_at)
                            .max(0),
                        Err(_) => 0,
                    }
                } else {
                    (now.saturating_duration_since(self.track_observed)
                        .as_micros() as i64
                        * 10)
                        .min(10_000_000)
                }
            } else {
                0
            };
            track
                .position
                .saturating_add(elapsed)
                .clamp(0, track.duration.max(0))
        })
    }

    fn toggle_lyrics(&mut self) {
        self.show_lyrics = !self.show_lyrics;
        if self.show_lyrics && self.words.is_none() {
            if let (Some(track), Some(updates)) = (self.track.clone(), self.music_updates.clone()) {
                std::thread::spawn(move || {
                    let words = lyrics::search(&track);
                    let _ = updates.send(Update::Lyrics(track.key(), words));
                });
            }
        }
        self.window.request_redraw();
    }

    fn leave_keyboard(&mut self) -> Option<HWND> {
        let previous = self.keyboard.take()?.previous;
        self.overlay.end_keyboard(previous);
        Some(previous)
    }

    fn request_control(&mut self, control: i32, now: Instant) {
        let previous = self.leave_keyboard();
        if control == 4 {
            // Cancellation does not need to dispatch into the previously focused window.
            self.pending_control = None;
            self.activate_control(control);
        } else if let Some(previous) = previous {
            // The foreground transition to a different thread can complete asynchronously.
            self.pending_control = Some((control, previous, now + Duration::from_millis(350)));
        } else {
            self.activate_control(control);
        }
    }

    fn keyboard_control(&mut self, first: i32, last: i32) -> Option<i32> {
        if self.keyboard.is_some() && !self.overlay.keyboard_foreground() {
            self.keyboard = None;
        }
        while let Some(key) = self.overlay.take_control_key() {
            if matches!(key, ControlKey::Toggle) && self.keyboard.is_none() {
                if first == 4 {
                    return Some(4);
                }
                if !self.fullscreen {
                    self.keyboard = self
                        .overlay
                        .begin_keyboard()
                        .map(|previous| KeyboardSession {
                            previous,
                            control: first,
                        });
                }
                continue;
            }
            let Some(session) = &mut self.keyboard else {
                continue;
            };
            session.control = session.control.clamp(first, last);
            match key {
                ControlKey::Toggle | ControlKey::Exit => {
                    self.leave_keyboard();
                }
                ControlKey::Previous => {
                    session.control = if session.control == first {
                        last
                    } else {
                        session.control - 1
                    };
                }
                ControlKey::Next => {
                    session.control = if session.control == last {
                        first
                    } else {
                        session.control + 1
                    };
                }
                ControlKey::Activate => {
                    return Some(session.control);
                }
            }
        }
        if let Some(session) = &mut self.keyboard {
            session.control = session.control.clamp(first, last);
        }
        None
    }

    fn activate_control(&mut self, control: i32) {
        use crate::CapsuleAction::*;
        let action = match control {
            0 => Some(Command),
            1 => Some(Dictate),
            2 => Some(Write),
            3 => Some(Tools),
            4 => {
                self.feedback.clear();
                self.clear_answer();
                let now = Instant::now();
                self.stop_voice_indicator(now);
                self.eyes.react(now, 0.35);
                Some(Cancel)
            }
            5 => {
                self.feedback.clear();
                self.clear_answer();
                self.transcript.clear();
                self.transcript_until = None;
                self.correction = None;
                self.collapsed = true;
                None
            }
            _ => None,
        };
        if let (Some(sender), Some(action)) = (&self.actions, action) {
            let _ = sender.send(action);
        }
    }

    fn stop_voice_indicator(&mut self, now: Instant) {
        self.clear_cancelled_transcript(now);
        self.scan = ScanGlow::default();
        self.mic = Level::default();
        self.playback = Level::default();
        if self.state != VoiceState::Idle {
            self.state = VoiceState::Cancelled;
            self.state_started = now;
        }
    }

    fn update_voice_indicator(&mut self, state: VoiceState, now: Instant) {
        let age = now.saturating_duration_since(self.state_started);
        let mic = self
            .mic
            .sample(state == VoiceState::Listening, self.reduced, now);
        let playback = self
            .playback
            .sample(state == VoiceState::Speaking, self.reduced, now);
        self.capsule.set_listening(state == VoiceState::Listening);
        self.capsule.set_audio(mic);
        self.capsule.set_speaking(state == VoiceState::Speaking);
        self.capsule.set_playback(playback);

        let scan = self.scan.sample(state, age, now, self.reduced);
        self.capsule.set_scan_opacity(scan);
        let thinking =
            if !self.reduced && matches!(state, VoiceState::Thinking | VoiceState::Executing) {
                age.as_secs_f32().rem_euclid(THINKING_PERIOD) / THINKING_PERIOD
            } else {
                -1.
            };
        if self.capsule.get_thinking() != thinking {
            self.capsule.set_thinking(thinking);
            self.window.request_redraw();
        }
    }

    #[cfg(test)]
    fn test_pointer(&mut self, x: f32, y: f32) {
        let scale = self.layout.render_dpi as f32 / 96.;
        self.pointer_override = Some(windows::Win32::Foundation::POINT {
            x: self.layout.origin.x + ((SIZE.0 as f32 / 2. + x) * scale).round() as i32,
            y: self.layout.origin.y + (y * scale).round() as i32,
        });
    }

    fn update(&mut self, now: Instant) {
        if self.volume.is_some_and(|(_, end)| now >= end) {
            self.volume = None;
            self.window.request_redraw();
        }
        if self.feedback.expire(now) {
            self.window.request_redraw();
        }
        self.morph.advance(now, self.reduced);
        let pose = self.morph.sample(now);
        if now >= self.next_poll {
            self.next_poll = now + Duration::from_millis(180);
            self.fullscreen = self.interactive && self.overlay.fullscreen(self.monitor);
        }
        let cursor = self.overlay.cursor();
        #[cfg(test)]
        let cursor = self.pointer_override.unwrap_or(cursor);
        let idle_controls = self.state == VoiceState::Idle && !self.feedback.visible();
        let can_cancel = voice_active(self.state);
        let (first, last) = if idle_controls { (0, 3) } else { (4, 4) };
        let keyboard_action = if idle_controls || can_cancel {
            self.keyboard_control(first, last)
        } else {
            self.leave_keyboard();
            while self.overlay.take_control_key().is_some() {}
            None
        };
        let show_modes = idle_controls && self.keyboard.is_some();
        let focused = self.keyboard.as_ref().map_or(-1, |session| session.control);
        let scale = self.layout.render_dpi as f32 / 96.;
        let dx = (cursor.x - self.layout.origin.x) as f32 / scale - SIZE.0 as f32 / 2.;
        let dy = (cursor.y - self.layout.origin.y) as f32 / scale;
        if !self.fullscreen {
            self.curtain_until = None;
        }
        let revealed = self.curtain_until.is_some_and(|until| now < until);
        let curtain_hover =
            dx.abs() <= Pose::MINIMAL.width / 2. && (0. ..=CURTAIN_HOVER_DEPTH).contains(&dy);
        let body_hover = dx.abs() < pose.width / 2. + 5.
            && dy >= if self.fullscreen { 0. } else { pose.top() - 5. }
            && dy <= pose.height + pose.top() + if self.hover { 3. } else { 0. };
        let was_hovered = self.hover;
        self.hover = self.interactive
            && if self.fullscreen {
                curtain_hover || ((revealed || can_cancel) && body_hover)
            } else {
                body_hover
            };
        if self.fullscreen && self.hover {
            self.curtain_until = Some(now + CURTAIN_LINGER);
        }
        // Voice activation presents the capsule even when the pointer never
        // enters the curtain. Only pointer-driven disclosure uses a deadline.
        let revealed = self.curtain_until.is_some_and(|until| now < until);
        let passive_fullscreen = show_curtain(self.fullscreen, can_cancel, revealed);
        self.overlay
            .hit_transparent(!self.interactive || passive_fullscreen);
        let can_show_music = self.keyboard.is_none() && !self.fullscreen && idle_controls;
        let track_available = self
            .track
            .as_ref()
            .is_some_and(|track| track.playing || self.show_music);
        let click = self.overlay.take_click();
        let with_coordinates = |point: windows::Win32::Foundation::POINT| {
            (
                point.x as f32 / scale - SIZE.0 as f32 / 2.,
                point.y as f32 / scale,
            )
        };
        let was_showing_music = self.show_music;
        let music_edge = |point| {
            let (x, y) = with_coordinates(point);
            Body::new(pose).contains(x, y) && x >= pose.width / 2. - 30.
        };
        let open_music =
            click.is_some_and(|(start, release)| music_edge(start) && music_edge(release));
        self.show_music =
            can_show_music && track_available && self.hover && (was_showing_music || open_music);
        let down = self.overlay.pressed_at().map(with_coordinates);
        let wheel = self.overlay.take_wheel();
        let top = self.capsule.get_transcript_y();
        let height = self.capsule.get_answer_height();
        if self.interactive
            && !passive_fullscreen
            && self.capsule.get_answer_visible()
            && dx.abs() < self.capsule.get_answer_width() / 2.
            && (top..top + height).contains(&dy)
        {
            if self.answer_until.is_some() {
                self.answer_until = Some(now + ANSWER_LINGER);
            }
            if wheel != 0 && self.state != VoiceState::Speaking {
                let max = (self.capsule.get_answer_content_height() - height).max(0.);
                let scroll = self.capsule.get_answer_scroll() - wheel as f32 * 0.45;
                self.capsule.set_answer_scroll(scroll.clamp(0., max));
            }
        }
        if self.show_music {
            if self.hover && wheel != 0 {
                if let Some(media) = &self.media {
                    let _ = media.send(Control::Volume(
                        (wheel as f32 / 120. * 0.05).clamp(-0.2, 0.2),
                    ));
                }
            }
            if let Some((_, release)) = click.filter(|_| was_showing_music) {
                let (x, y) = with_coordinates(release);
                if (61. ..91.).contains(&y) && (96. ..142.).contains(&x) {
                    self.toggle_lyrics();
                } else if let Some(media) = &self.media {
                    let command = if (61. ..91.).contains(&y) && x.abs() < 90. {
                        Some(if x < -30. {
                            Control::Previous
                        } else if x > 30. {
                            Control::Next
                        } else {
                            Control::Toggle
                        })
                    } else if (45. ..61.).contains(&y) && x.abs() <= 86. {
                        Some(Control::Seek(((x + 86.) / 172.).clamp(0., 1.)))
                    } else {
                        None
                    };
                    if let Some(command) = command {
                        let _ = media.send(command);
                    }
                }
            }
        } else {
            self.show_lyrics = false;
        }
        let position = self.position(now);
        let progress = self
            .track
            .as_ref()
            .filter(|track| track.duration > 0)
            .map_or(0., |track| position as f32 / track.duration as f32);
        self.capsule.set_progress(progress);
        self.capsule
            .set_progress_opacity(pose.music * ((pose.width - 190.) / 110.).clamp(0., 1.));
        if self.show_music && (self.progress - progress).abs() > 0.002 {
            self.progress = progress;
            self.window.request_redraw();
        }
        let button_at = |x: f32, y: f32| {
            if !self.interactive || passive_fullscreen || self.show_music || pose.morph < 0.92 {
                return -1;
            }
            pose.control_at(x, y, show_modes, can_cancel)
        };
        let highlighted = button_at(dx, dy);
        let clicked = click.map_or(-1, |(start, release)| {
            let (start_x, start_y) = with_coordinates(start);
            let (x, y) = with_coordinates(release);
            matching_control(button_at(start_x, start_y), button_at(x, y))
        });
        let pressed = down.map_or(-1, |(x, y)| matching_control(button_at(x, y), highlighted));
        self.capsule.set_highlighted_control(highlighted);
        self.capsule.set_pressed_control(pressed);
        self.capsule.set_focused_control(focused);
        if self.hovered_control != highlighted {
            self.hovered_control = highlighted;
            self.hover_since = now;
        }
        let hinted = if focused >= 0 {
            focused
        } else if pressed < 0 && now.saturating_duration_since(self.hover_since) >= TOOLTIP_DELAY {
            highlighted
        } else {
            -1
        };
        let hint = CONTROL_LABELS.get(hinted as usize).copied().unwrap_or("");
        if self.capsule.get_control_hint().as_str() != hint {
            self.capsule.set_control_hint(hint.into());
        }
        let body = Body::new(pose);
        let surface_pressed = !passive_fullscreen
            && !self.show_music
            && down.is_some_and(|(x, y)| body.contains(x, y) && body.contains(dx, dy));
        if surface_pressed && !self.eyes.pressed {
            self.eyes.react(now, 0.35);
        } else if self.hover && !was_hovered && self.state == VoiceState::Idle {
            self.eyes.react(now, 1.2);
        }
        self.eyes.pressed = surface_pressed;
        let pointer =
            (self.interactive && !passive_fullscreen && pose.music < 0.5 && dy >= pose.top() - 5.)
                .then_some((dx, dy - pose.face_y()));
        self.eyes.blink_if_idle(
            now,
            self.state == VoiceState::Idle
                && pose.minimal < 0.5
                && pose.music < 0.5
                && !self.reduced,
        );
        let (gaze_x, gaze_y, eye_height) = self.eyes.sample(pointer, now, self.reduced);
        self.capsule.set_gaze_x(gaze_x);
        self.capsule.set_gaze_y(gaze_y);
        self.capsule.set_eye_height(eye_height);
        let press_duration = if surface_pressed {
            PRESS
        } else {
            POINTER_LEAVE
        };
        self.pressure.retarget(
            surface_pressed,
            now,
            if self.reduced {
                Duration::ZERO
            } else {
                press_duration
            },
        );
        let value = self.pressure.sample(now);
        if (self.pressure_value - value).abs() >= 0.001 || value == 0. && self.pressure_value != 0.
        {
            self.pressure_value = value;
            self.window.request_redraw();
        }
        self.capsule.set_show_modes(show_modes);
        self.capsule.set_show_cancel(can_cancel);
        let show_cancel = can_cancel && (self.hover || focused == 4 || pressed == 4);
        let cancel_duration = if self.reduced {
            Duration::ZERO
        } else if show_cancel {
            POINTER_ENTER
        } else {
            POINTER_LEAVE
        };
        self.cancel_opacity
            .retarget(show_cancel, now, cancel_duration);
        self.capsule
            .set_cancel_opacity(self.cancel_opacity.sample(now));
        if let Some(control) = keyboard_action.or((clicked >= 0).then_some(clicked)) {
            self.request_control(control, now);
        }
        if let Some((control, previous, deadline)) = self.pending_control {
            if now >= deadline
                || !(idle_controls || can_cancel)
                || !(first..=last).contains(&control)
            {
                self.pending_control = None;
            } else if Overlay::is_foreground(previous) {
                self.pending_control = None;
                self.activate_control(control);
            }
        }
        if self.collapsed && self.state == VoiceState::Idle && !self.hover {
            self.collapsed = false;
        }
        self.update_text(now);
        let (phase_state, status) = self.feedback.caption(self.state);
        // The face and audio cues communicate routine voice states without captions.
        let status = if matches!(
            phase_state,
            VoiceState::Wake
                | VoiceState::Listening
                | VoiceState::Recognizing
                | VoiceState::Thinking
                | VoiceState::Speaking
        ) || status == "Готово"
        {
            ""
        } else {
            status
        };
        let notice =
            if self.feedback.visible() && !self.collapsed && phase_state != VoiceState::Cancelled {
                status
            } else {
                ""
            };
        if self.capsule.get_notice_text().as_str() != notice {
            self.capsule.set_notice_text(notice.into());
        }
        let (caption, opacity) = self.caption.update(status, now, self.reduced);
        if self.capsule.get_status_text().as_str() != caption {
            self.capsule.set_status_text(caption.into());
        }
        let phase = match phase_state {
            VoiceState::Idle => 0,
            VoiceState::Wake => 0,
            VoiceState::Listening => 1,
            VoiceState::Recognizing => 4,
            VoiceState::Thinking => 2,
            VoiceState::Executing => 5,
            VoiceState::Speaking => 3,
            VoiceState::Success => 6,
            VoiceState::Error => 7,
            VoiceState::Cancelled => 8,
        };
        self.capsule.set_notice_phase(phase);
        if caption == status {
            self.capsule.set_phase(phase);
        }
        self.capsule.set_caption_opacity(opacity);

        let target = if passive_fullscreen {
            Pose::MINIMAL
        } else if self.transcript_fade.sample(now) > 0. {
            Pose::EXPANDED
        } else if self.collapsed && self.keyboard.is_none() {
            Pose::IDLE
        } else if self.feedback.warning()
            || matches!(
                self.state,
                VoiceState::Recognizing | VoiceState::Thinking | VoiceState::Executing
            )
            || !self.transcript.is_empty()
            || !self.answer.is_empty()
            || (self.state == VoiceState::Idle && !status.is_empty())
        {
            Pose::EXPANDED
        } else if self.state != VoiceState::Idle {
            Pose::ACTIVE
        } else if self.show_music {
            if self.show_lyrics {
                Pose::LYRICS
            } else {
                Pose::MUSIC
            }
        } else if self.hover || self.keyboard.is_some() {
            Pose::HOVER
        } else {
            Pose::IDLE
        };
        self.morph.retarget(target, now, self.reduced);
        let pose = self.morph.sample(now);
        if self.pose != Some(pose) {
            self.pose = Some(pose);
            self.window.request_redraw();
            self.capsule.set_face_y(pose.face_y());
            self.capsule.set_face_open(pose.morph);
            self.capsule
                .set_face_opacity((1. - 2. * pose.minimal).max(0.) * (1. - pose.music));
            self.capsule
                .set_control_opacity((pose.morph - 0.72).max(0.) / 0.28 * (1. - pose.music));
            self.capsule.set_status_opacity(pose.content);
            self.capsule.set_display_opacity(1. - pose.minimal);
            self.capsule.set_status_width(pose.width);
            let (cancel_x, cancel_y) = pose.cancel_origin();
            self.capsule.set_cancel_x(cancel_x);
            self.capsule.set_cancel_y(cancel_y);
            self.capsule.set_cancel_size(CANCEL_SIZE);
            self.capsule.set_status_y(pose.height + pose.top() - 23.);
        }
        let card_top = pose.height + pose.top() + 7.;
        self.capsule.set_notice_y(card_top);
        let notice_space = if notice.is_empty() {
            0.
        } else {
            NOTICE_HEIGHT_WITH_GAP
        };
        self.capsule.set_transcript_y(card_top + notice_space);
        let text_space =
            if self.capsule.get_transcript_opacity() > 0. || self.capsule.get_answer_visible() {
                MAX_TEXT_CARD_HEIGHT
            } else {
                0.
            };
        self.capsule
            .set_cards_fit(card_top + notice_space + text_space <= SIZE.1 as f32);
        self.capsule
            .set_music_indicator(if pose.music > 0. && self.visualizer {
                pose.music
            } else {
                0.
            });
        if self.visualizer && !self.fullscreen && !self.reduced && self.show_music {
            if self.meter.is_none() {
                self.meter = crate::spectrum::Meter::start().ok();
            }
        } else {
            self.meter = None;
        }
        let [a, b, c, d, e] = self
            .meter
            .as_ref()
            .map_or([0.; 5], crate::spectrum::Meter::levels);
        self.capsule.set_band_a(a);
        self.capsule.set_band_b(b);
        self.capsule.set_band_c(c);
        self.capsule.set_band_d(d);
        self.capsule.set_band_e(e);
        self.capsule.set_music_x(pose.width / 2. - 17.);
        self.capsule.set_music_y(pose.height / 2.);
        if self.status != status {
            self.status = status.to_owned();
            self.window.request_redraw();
        }
        self.update_voice_indicator(phase_state, now);
        platform::update_timers_and_animations();
    }
}

struct Eyes {
    x: Spring,
    y: Spring,
    frame: Instant,
    reaction: Option<(Instant, f32)>,
    next_blink: Option<Instant>,
    blink_started: Option<Instant>,
    blink_count: usize,
    pressed: bool,
}

impl Eyes {
    fn new(now: Instant) -> Self {
        Self {
            x: Spring::new(0., 240., 30.),
            y: Spring::new(0., 240., 30.),
            frame: now,
            reaction: None,
            next_blink: None,
            blink_started: None,
            blink_count: 0,
            pressed: false,
        }
    }

    fn react(&mut self, now: Instant, height: f32) {
        self.reaction = (height != 1.).then_some((now, height));
    }

    fn running(&self) -> bool {
        self.reaction.is_some()
            || self.blink_started.is_some()
            || self.x.running()
            || self.y.running()
    }

    fn blink_if_idle(&mut self, now: Instant, enabled: bool) {
        if !enabled {
            self.next_blink = None;
            self.blink_started = None;
            return;
        }
        let cadence = [7100, 5300, 8700, 6200];
        let interval = Duration::from_millis(cadence[self.blink_count % cadence.len()]);
        if now >= *self.next_blink.get_or_insert(now + interval) && self.reaction.is_none() {
            self.blink_started = Some(now);
            self.next_blink = None;
            self.blink_count = self.blink_count.wrapping_add(1);
        }
    }

    fn sample(
        &mut self,
        pointer: Option<(f32, f32)>,
        now: Instant,
        reduced: bool,
    ) -> (f32, f32, f32) {
        let (x, y) = pointer.filter(|_| !reduced).unwrap_or_default();
        self.x.aim((x / 70.).clamp(-1., 1.) * EYE_GAZE_X);
        self.y.aim((y / 58.).clamp(-1., 1.) * EYE_GAZE_Y);
        let dt = elapsed(now, &mut self.frame);
        self.x.advance(dt, reduced);
        self.y.advance(dt, reduced);
        let mut height = 1.;
        if let Some((start, target)) = self.reaction {
            let elapsed = now.saturating_duration_since(start);
            if reduced || elapsed >= EYE_REACTION_TIME {
                self.reaction = None;
            } else {
                let t = elapsed.as_secs_f32() / EYE_REACTION_TIME.as_secs_f32();
                height += (target - 1.) * (std::f32::consts::PI * t).sin().powi(2);
            }
        }
        if let Some(start) = self.blink_started {
            let age = now.saturating_duration_since(start);
            if reduced || age >= BLINK_TIME {
                self.blink_started = None;
            } else {
                let t = age.as_secs_f32() / BLINK_TIME.as_secs_f32();
                height *= 1. - 0.78 * (std::f32::consts::PI * t).sin().powi(2);
            }
        }
        (
            self.x.value.clamp(-EYE_GAZE_X, EYE_GAZE_X),
            self.y.value.clamp(-EYE_GAZE_Y, EYE_GAZE_Y),
            height,
        )
    }
}

#[derive(Default)]
struct ScanGlow {
    recognizing: bool,
    opacity: f32,
    release: Option<(Instant, f32)>,
}

impl ScanGlow {
    fn sample(&mut self, state: VoiceState, age: Duration, now: Instant, reduced: bool) -> f32 {
        let recognizing = state == VoiceState::Recognizing;
        if state == VoiceState::Cancelled || reduced {
            self.release = None;
        } else if self.recognizing && !recognizing {
            // A new state can arrive between render ticks. Fade the last visible opacity.
            self.release = (self.opacity > 0.).then_some((now, self.opacity));
        }
        self.recognizing = recognizing;

        let release = self.release.map_or(0., |(start, opacity)| {
            let progress = now.saturating_duration_since(start).as_secs_f32() / FAST.as_secs_f32();
            opacity * (1. - ease(progress))
        });
        if release == 0. {
            self.release = None;
        }
        let pulse = if !recognizing {
            0.
        } else if reduced {
            0.52
        } else if age < SCAN_TIME {
            let phase = ease(age.as_secs_f32() / SCAN_TIME.as_secs_f32());
            (std::f32::consts::PI * phase).sin()
        } else {
            0.
        };
        self.opacity = pulse.max(release);
        self.opacity
    }
}

#[derive(Default)]
struct Level {
    latest: Option<(f32, Instant)>,
    sampled_at: Option<Instant>,
    filtered: f32,
}

impl Level {
    fn set(&mut self, level: f32, now: Instant) {
        if level.is_finite() {
            self.latest = Some((level.clamp(0., 1.), now));
        }
    }

    fn sample(&mut self, visible: bool, reduced: bool, now: Instant) -> f32 {
        if !visible {
            *self = Self::default();
            return 0.;
        }
        let target = self.latest.map_or(0., |(level, at)| {
            if now.saturating_duration_since(at) < LEVEL_TIMEOUT {
                level
            } else {
                0.
            }
        });
        let frame_count = self.sampled_at.replace(now).map_or(1., |previous| {
            now.saturating_duration_since(previous).as_secs_f32() / FRAME.as_secs_f32()
        });
        let delta = target - self.filtered;
        if reduced || delta.abs() < 0.02 {
            self.filtered = target;
        } else {
            self.filtered += delta * (1. - 0.65_f32.powf(frame_count));
        }
        self.filtered
    }
}

fn matching_control(start: i32, end: i32) -> i32 {
    if start == end {
        end
    } else {
        -1
    }
}

struct EnteringWord {
    elapsed: Duration,
    width: f32,
    height: f32,
    bottom: f32,
}

pub(super) struct Frame<'a> {
    pub body: Body,
    entering: Option<EnteringWord>,
    track: Option<&'a Track>,
    lyrics: Option<Option<&'a LyricsReply>>,
    position: i64,
    volume: Option<Option<u8>>,
    pose: Pose,
}

impl Frame<'_> {
    pub(super) fn animate_reply(
        &self,
        pixels: &mut [PremultipliedRgbaColor],
        stride: u32,
        scale: f32,
    ) {
        let Some(word) = &self.entering else { return };
        // Keep Slint's final wrapping. Only the ink of the incoming word moves.
        let px = |dip: f32| (dip * scale).round() as u32;
        let y = px(word.bottom - word.height);
        let h = px(word.bottom).saturating_sub(y);
        let left = px(SIZE.0 as f32 / 2. - 165.);
        let right = px(SIZE.0 as f32 / 2. + 165.).min(stride);
        if left >= right || h == 0 || y + h > pixels.len() as u32 / stride {
            return;
        }
        let at = |col, row| ((y + row) * stride + col) as usize;
        let Some(last) = (left..right)
            .rev()
            .find(|&x| (0..h).any(|r| pixels[at(x, r)].red > 48))
        else {
            return;
        };
        let x = (last + 1).saturating_sub(px(word.width)).max(left);
        let w = (last + 1 + px(1.)).min(right) - x;
        const BG: u8 = 0x1b;
        let mut ink = image::GrayImage::from_fn(w, h, |col, row| {
            image::Luma([pixels[at(x + col, row)].red.saturating_sub(BG)])
        });
        crate::motion::reveal_word(&mut ink, word.elapsed, scale);
        for (col, row, value) in ink.enumerate_pixels() {
            let p = &mut pixels[at(x + col, row)];
            p.red = BG.saturating_add(value[0]);
            p.green = p.red;
            p.blue = p.red;
        }
    }

    pub(super) fn labels(&self) -> [crate::win::Label<'_>; 11] {
        use crate::win::Label;
        let label = |text, width, top, opacity, centered, offset| Label {
            text,
            width,
            top,
            height: 18.,
            opacity,
            centered,
            offset,
        };
        let (title, artist, toggle) = self.track.map_or(("", "", ""), |track| {
            (
                track.title.as_str(),
                track.artist.as_str(),
                if track.playing { "Ⅱ" } else { "▶" },
            )
        });
        let music = self.pose.music;
        let (current, previous, next) = match self.lyrics {
            None => ("", "", ""),
            Some(None) => ("Поиск текста песни…", "", ""),
            Some(Some(LyricsReply::Ready(words))) => {
                let (previous, next) = words.adjacent_lines(self.position);
                (words.line(self.position), previous, next)
            }
            Some(Some(LyricsReply::Missing)) => ("В LRCLIB нет текста этой версии трека", "", ""),
            Some(Some(LyricsReply::Unavailable)) => ("LRCLIB недоступен", "", ""),
        };
        let lyrics_opacity = music * ((self.pose.height - 92.) / 44.).clamp(0., 1.);
        [
            label(title, 256., 15., music, true, 0.),
            label(artist, 246., 34., 0.74 * music, true, 0.),
            label("⏮", 22., 62., music, true, -60.),
            label(toggle, 22., 62., music, true, 0.),
            label("⏭", 22., 62., music, true, 60.),
            label("Текст", 48., 62., music, true, 119.),
            label(previous, 135., 92., lyrics_opacity * 0.65, true, -149.),
            label(current, 145., 92., lyrics_opacity, true, 0.),
            label(next, 135., 92., lyrics_opacity * 0.65, true, 149.),
            label(
                if self.volume == Some(None) {
                    "Громкость приложения недоступна"
                } else {
                    ""
                },
                235.,
                31.,
                music,
                true,
                0.,
            ),
            label(
                if matches!(self.volume, Some(Some(_))) {
                    "Громкость приложения изменена"
                } else {
                    ""
                },
                235.,
                31.,
                music,
                true,
                0.,
            ),
        ]
    }
}
#[derive(Clone, Copy)]
pub(super) struct Body {
    width: f32,
    height: f32,
    top: f32,
    radius: f32,
    shade: u16,
    minimal: f32,
    thinking: f32,
}

impl Body {
    fn new(pose: Pose) -> Self {
        Self::with_pressure(pose, 0.)
    }

    fn with_pressure(pose: Pose, pressure: f32) -> Self {
        let radius = (pose.height / 2.).min(pose.width / 2.);
        Self {
            width: pose.width,
            height: pose.height,
            radius,
            top: pose.top(),
            minimal: pose.minimal,
            shade: (6. + 4. * pose.hover_light + 7. * pressure).round() as u16,
            thinking: -1.,
        }
    }

    fn contains(self, x: f32, y: f32) -> bool {
        let y = y - self.top;
        (0. ..self.height).contains(&y) && x.abs() < self.half_width(y)
    }

    pub(super) fn composite(self, pixels: &mut [PremultipliedRgbaColor], width: u32, scale: f32) {
        const RIM: f32 = 0.82;
        let center_px = width as f32 / 2.;
        let width = width as usize;
        let light = 1. - self.minimal;
        let active = self.thinking >= 0. && light > 0.;
        let halo_radius = if active { 4. + 3. * light } else { 4. };
        let direction = (self.thinking * std::f32::consts::TAU).sin_cos();
        let first_row = ((self.top - halo_radius) * scale).floor().max(0.) as usize;
        let end_row = ((self.top + self.height + halo_radius) * scale).ceil() as usize;
        let subpixels = [0.125, 0.375, 0.625, 0.875];
        let core_half_width = self.width / 2. - self.radius;
        let outer_radius = self.radius + halo_radius;
        for (row, line) in pixels
            .chunks_exact_mut(width)
            .enumerate()
            .take(end_row)
            .skip(first_row)
        {
            let relative_y = (row as f32 + 0.5) / scale - self.top;
            let vertical = relative_y - self.height / 2.;
            let vertical_squared = vertical * vertical;
            let depth = relative_y / self.height;
            let upper_light = (1. - depth * 2.2).clamp(0., 1.);
            let lower_light = ((depth - 0.56) / 0.44).clamp(0., 1.);
            let upper_falloff = upper_light * upper_light;
            let lower_falloff = lower_light * lower_light;
            let shade = f32::from(self.shade) + (29. * upper_falloff + 7. * lower_falloff) * light;
            let base_rim = 25. + (37. + 126. * upper_falloff + 13. * lower_falloff) * light;
            let limits = subpixels.map(|sample| {
                let y = (row as f32 + sample) / scale - self.top;
                let outer = if (0. ..self.height).contains(&y) {
                    self.half_width(y) * scale
                } else {
                    0.
                };
                let inner = if (RIM..self.height - RIM).contains(&y) {
                    let arc = self.radius - RIM;
                    (core_half_width + (arc * arc - (y - self.radius).powi(2)).max(0.).sqrt())
                        * scale
                } else {
                    0.
                };
                (outer, inner)
            });
            let extent = (core_half_width
                + (outer_radius * outer_radius - vertical_squared)
                    .max(0.)
                    .sqrt())
                * scale;
            let first = (center_px - extent).floor().max(0.) as usize;
            let last = ((center_px + extent).ceil() as usize).min(width);
            let all_inside = limits
                .iter()
                .map(|&(_, inner)| inner)
                .fold(f32::INFINITY, f32::min);
            let angle_y = vertical / self.height;
            for (column, pixel) in line[first..last].iter_mut().enumerate() {
                if pixel.alpha == 255 {
                    continue;
                }
                let x = (column + first) as f32 - center_px;
                let dx = x + 0.5;
                let (outer, edge) = if dx.abs() + 0.5 <= all_inside {
                    (1., 0.)
                } else {
                    let coverage = |bound: f32| ((x + 1.).min(bound) - x.max(-bound)).clamp(0., 1.);
                    let (outer, inner) = limits.iter().fold((0., 0.), |(a, b), &(outer, inner)| {
                        (a + coverage(outer), b + coverage(inner))
                    });
                    (outer * 0.25, (outer - inner).max(0.) * 0.25)
                };
                let mut rim = base_rim;
                let mut halo = 0.;
                if edge > 0. || outer < 1. {
                    let horizontal = dx / scale;
                    let pulse = if active {
                        let angle_x = horizontal / self.width;
                        let dot = angle_x * direction.1 + angle_y * direction.0;
                        let norm = angle_x * angle_x + angle_y * angle_y;
                        let lobe =
                            ((dot * dot / norm.max(f32::EPSILON) - 0.46) / 0.54).clamp(0., 1.);
                        lobe * lobe
                    } else {
                        0.
                    };
                    rim = (rim + 220. * pulse * light).min(255.);
                    if outer < 1. {
                        let radial_x = (horizontal.abs() - core_half_width).max(0.);
                        let distance =
                            (radial_x * radial_x + vertical_squared).sqrt() - self.radius;
                        let fade = (1. - distance.max(0.) / halo_radius).max(0.);
                        let soft_falloff = fade * fade;
                        let tight_falloff = soft_falloff * fade;
                        halo = (7. * tight_falloff
                            + pulse * (108. * tight_falloff + 43. * soft_falloff))
                            * light
                            * (1. - outer);
                    }
                }
                let available = f32::from(255 - pixel.alpha) / 255.;
                let increment =
                    (available * (outer * shade + edge * (rim - shade) + halo)).round() as u8;
                let alpha = (available * (outer * 255. + halo * 1.5)).round() as u8;
                pixel.red += increment;
                pixel.green += increment;
                pixel.blue += increment;
                pixel.alpha += alpha;
            }
        }
    }

    fn half_width(self, y: f32) -> f32 {
        let distance_to_cap = y.min(self.height - y);
        let arc = radial((distance_to_cap / self.radius).clamp(0., 1.));
        self.width / 2. - self.radius * (1. - arc)
    }
}

fn radial(depth: f32) -> f32 {
    let distance = 1. - depth.clamp(0., 1.);
    (1. - distance * distance).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captions_stay_compact_until_the_answer_is_ready_to_read() {
        assert_eq!(answer_height(50., true), 50.);
        assert_eq!(answer_height(500., true), MAX_TEXT_CARD_HEIGHT);
        assert_eq!(answer_height(500., false), MAX_ANSWER_HEIGHT);
    }

    #[test]
    #[ignore = "opens a real Windows capsule and sends wheel input to its own overlay"]
    fn windows_long_answer_scroll() {
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::{SendMessageW, WM_MOUSEWHEEL},
        };
        let mut scene = ProductionScene::new(false).unwrap();
        scene.next_poll = Instant::now() + Duration::from_secs(20);
        scene.receive(Update::State(VoiceState::Thinking));
        scene.update(Instant::now());
        scene.receive(Update::State(VoiceState::Speaking));
        scene.reduced = false;
        scene.receive(Update::Answer("Синхронизация".into()));
        let start = scene.word_started.unwrap();
        let mut samples = Vec::new();
        for elapsed in [0, 90, 300] {
            let now = start + Duration::from_millis(elapsed);
            scene.update(now);
            scene.draw(now, None).unwrap();
            assert!(scene.capsule.get_entering_width() > 0.);
            let scale = scene.layout.render_dpi as f32 / 96.;
            let top = ((scene.capsule.get_transcript_y() + 7.) * scale).round() as usize;
            let rows = (scene.capsule.get_entering_height() * scale).round() as usize;
            let bright = scene
                .layout
                .pixels
                .chunks(scene.layout.width as usize)
                .skip(top)
                .take(rows)
                .flat_map(|line| &line[(115. * scale) as usize..(445. * scale) as usize])
                .filter(|p| p.red > 60)
                .count();
            samples.push(bright);
        }
        assert!(
            samples[0] < samples[1] && samples[1] < samples[2],
            "{samples:?}"
        );
        assert!(scene.word_started.is_none());
        let time = "Сейчас 12:34.";
        scene.reduced = true;
        scene.receive(Update::Answer(time.into()));
        scene.update(Instant::now());
        scene.draw(Instant::now(), None).unwrap();
        let answer_card = |scene: &ProductionScene| {
            let ui = &scene.capsule;
            assert!(ui.get_answer_visible());
            assert!(ui.get_notice_text().is_empty());
            assert_eq!(ui.get_answer_text().as_str(), time);
            let top =
                (ui.get_transcript_y() * scene.layout.render_dpi as f32 / 96.).round() as usize;
            let ink: Vec<_> = scene
                .layout
                .pixels
                .iter()
                .skip(top * scene.layout.width as usize)
                .map(|p| p.red)
                .collect();
            (
                ui.get_type_body(),
                ui.get_transcript_y(),
                ui.get_answer_width(),
                ui.get_answer_height(),
                ink,
            )
        };
        let before = answer_card(&scene);
        scene.receive(Update::State(VoiceState::Idle));
        scene.receive(Update::Result(VoiceState::Success, time.into()));
        scene.update(Instant::now());
        scene.draw(Instant::now(), None).unwrap();
        assert!(
            before == answer_card(&scene),
            "spoken reply changed size or pixels after completion"
        );
        scene.receive(Update::Result(VoiceState::Success, "Готово".into()));
        assert!(scene.answer.is_empty());
        scene.receive(Update::State(VoiceState::Speaking));
        let text = "Ответ на вопрос о процессоре и памяти. ".repeat(35);
        scene.receive(Update::Answer(text.clone()));
        scene.update(Instant::now());
        scene.draw(Instant::now(), None).unwrap();
        assert_eq!(scene.capsule.get_answer_height(), MAX_TEXT_CARD_HEIGHT);
        assert!(scene.capsule.get_answer_scroll() > 0.);
        scene.receive(Update::State(VoiceState::Idle));
        scene.reduced = true;
        scene.update(Instant::now());
        scene.draw(Instant::now(), None).unwrap();
        assert_eq!(scene.capsule.get_answer_scroll(), 0.);
        let height = scene.capsule.get_answer_height();
        assert_eq!(height, MAX_ANSWER_HEIGHT);
        assert_eq!(scene.capsule.get_answer_text().as_str(), text);
        assert_eq!(scene.capsule.get_answer_opacity(), 1.);
        let max = scene.capsule.get_answer_content_height() - height;
        assert!(max > 0.);
        scene.test_pointer(0., scene.capsule.get_transcript_y() + 45.);
        for (delta, expected) in [(-12000_i16, max), (12000, 0.)] {
            unsafe {
                SendMessageW(
                    HWND(scene.overlay.hwnd()),
                    WM_MOUSEWHEEL,
                    WPARAM((delta as u16 as usize) << 16),
                    LPARAM(0),
                );
            }
            scene.update(Instant::now());
            scene.draw(Instant::now(), None).unwrap();
            assert_eq!(scene.capsule.get_answer_scroll(), expected);
        }
        scene.capsule.set_answer_scroll(max + 75.);
        scene.update(Instant::now());
        assert_eq!(scene.capsule.get_answer_scroll(), max);
        scene.receive(Update::State(VoiceState::Listening));
        scene.update(Instant::now());
        scene.draw(Instant::now(), None).unwrap();
        assert!(!scene.capsule.get_answer_visible());
        assert_eq!(scene.capsule.get_answer_scroll(), 0.);
    }

    #[test]
    #[ignore = "opens production capsule; tests warning rendering and Reduced Motion on Windows"]
    fn piper_warning_renders_above_reply_and_dismisses_on_new_input() {
        let mut scene = ProductionScene::new(false).unwrap();
        let render = |scene: &mut ProductionScene| {
            scene.update(Instant::now());
            scene
                .layout
                .draw(
                    &scene.window,
                    &scene.overlay,
                    ProductionScene::render_body(
                        scene.pose,
                        scene.pressure_value,
                        None,
                        None,
                        0,
                        None,
                    ),
                    None,
                )
                .unwrap();
        };
        for reduced in [false, true] {
            scene.reduced = reduced;
            scene.capsule.set_reduced_motion(reduced);
            scene.receive(Update::State(VoiceState::Thinking));
            scene.receive(Update::Warning(
                "Нет озвучивания. Включите голос в трее.".into(),
            ));
            scene.receive(Update::State(VoiceState::Idle));
            scene.receive(Update::Result(
                VoiceState::Success,
                "Громкость 100%.".into(),
            ));
            scene.fullscreen = true;
            scene.test_pointer(0., 2.);
            scene.next_poll = Instant::now() + Duration::from_secs(20);
            for _ in 0..30 {
                render(&mut scene);
                std::thread::sleep(Duration::from_millis(16));
            }
            assert_eq!(
                scene.capsule.get_status_text().as_str(),
                "Нет озвучивания. Включите голос в трее."
            );
            assert!(scene.capsule.get_caption_opacity() > 0.99);
            assert!((scene.pose.unwrap().width - Pose::EXPANDED.width).abs() < 0.1);
            assert_eq!(
                scene.capsule.get_notice_text().as_str(),
                "Нет озвучивания. Включите голос в трее."
            );
            assert!(!scene.capsule.get_show_modes());
            println!(
                "warning_rendered reduced={reduced} fullscreen-policy=true width={} opacity={}",
                scene.pose.unwrap().width,
                scene.capsule.get_caption_opacity()
            );
            scene.activate_control(5);
            assert!(!scene.feedback.visible());
            scene.receive(Update::Warning("Нет озвучивания".into()));
            scene.receive(Update::State(VoiceState::Listening));
            for _ in 0..30 {
                render(&mut scene);
                std::thread::sleep(Duration::from_millis(16));
            }
            assert!(scene.capsule.get_status_text().is_empty());
            assert!(!scene.feedback.warning());
        }
    }

    #[test]
    #[ignore = "opens the production overlay on the Windows desktop"]
    fn transcript_card_renders_fades_and_updates_live() {
        let mut scene = ProductionScene::new(false).unwrap();
        scene.next_poll = Instant::now() + Duration::from_secs(20);
        scene.test_pointer(100., 90.);
        // Cover both settings regardless of the system preference on this PC.
        scene.reduced = false;
        scene.capsule.set_reduced_motion(false);
        let frame = |scene: &mut ProductionScene| {
            scene.update(Instant::now());
            scene
                .layout
                .draw(&scene.window, &scene.overlay, None, None)
                .unwrap();
            let scale = scene.layout.render_dpi as f32 / 96.;
            let x = scene.layout.width as usize / 2 + (155. * scale) as usize;
            let y = ((scene.capsule.get_transcript_y() + 14.) * scale) as usize;
            scene.layout.pixels[y * scene.layout.width as usize + x].alpha
        };
        let sample = |scene: &mut ProductionScene| {
            (0..24)
                .map(|_| {
                    std::thread::sleep(Duration::from_millis(16));
                    frame(scene)
                })
                .collect::<Vec<_>>()
        };

        scene.receive(Update::State(VoiceState::Listening));
        scene.receive(Update::Transcript("Первая часть".into()));
        let appearing = sample(&mut scene);
        println!("appearing alpha: {appearing:?}");
        assert!(appearing.iter().any(|&alpha| (1..255).contains(&alpha)));
        assert_eq!(appearing.last(), Some(&255));

        scene.receive(Update::Transcript("Первая часть и продолжение".into()));
        assert_eq!(frame(&mut scene), 255);
        assert_eq!(
            scene.capsule.get_transcript_text().as_str(),
            "Первая часть и продолжение"
        );
        assert!(sample(&mut scene).iter().all(|&alpha| alpha == 255));

        let height = scene.capsule.get_transcript_height();
        scene.receive(Update::State(VoiceState::Thinking));
        let disappearing = (0..24)
            .map(|_| {
                std::thread::sleep(Duration::from_millis(16));
                let alpha = frame(&mut scene);
                if (1..255).contains(&alpha) {
                    assert_eq!(scene.capsule.get_transcript_height(), height);
                }
                alpha
            })
            .collect::<Vec<_>>();
        println!("disappearing alpha: {disappearing:?}");
        assert!(disappearing.iter().any(|&alpha| (1..255).contains(&alpha)));
        assert_eq!(disappearing.last(), Some(&0));
        assert!(scene.capsule.get_transcript_text().is_empty());

        scene.receive(Update::State(VoiceState::Recognizing));
        scene.receive(Update::Transcript("Почему стейк белый".into()));
        scene.receive(Update::FinalTranscript("Почему снег белый?".into()));
        scene.receive(Update::State(VoiceState::Thinking));
        frame(&mut scene);
        assert_eq!(
            scene.capsule.get_transcript_text().as_str(),
            "Почему снег белый?"
        );
        assert!(scene.transcript_until.is_some());
        scene.update(Instant::now() + Duration::from_secs(4));
        assert!(scene.transcript.is_empty());
        scene.receive(Update::State(VoiceState::Idle));
        scene.fullscreen = true;
        scene.test_pointer(0., 2.);
        scene.next_poll = Instant::now() + Duration::from_secs(20);
        scene.receive(Update::FinalTranscript("Отменяемая фраза".into()));
        frame(&mut scene);
        assert!(scene.morph.target == Pose::EXPANDED);
        sample(&mut scene);
        assert_eq!(scene.capsule.get_transcript_opacity(), 1.);
        scene.receive(Update::Result(VoiceState::Cancelled, "Отменено".into()));
        frame(&mut scene);
        assert!(scene.transcript.is_empty());
        assert_eq!(scene.capsule.get_transcript_opacity(), 0.);
        assert!(scene.capsule.get_transcript_text().is_empty());
        scene.receive(Update::State(VoiceState::Idle));
        scene.receive(Update::FinalTranscript("Закрываемая фраза".into()));
        sample(&mut scene);
        scene.activate_control(5);
        let dismissed = Instant::now();
        scene.update(dismissed);
        scene.update(dismissed + POINTER_LEAVE / 2);
        assert!(scene.transcript_until.is_none());
        assert!(scene.morph.target == Pose::EXPANDED);
        assert!(scene.capsule.get_transcript_opacity() > 0.);
        scene.update(dismissed + POINTER_LEAVE + Duration::from_millis(16));
        assert_eq!(scene.capsule.get_transcript_opacity(), 0.);
        assert!(scene.capsule.get_transcript_text().is_empty());
        scene.fullscreen = false;
        scene.pointer_override = None;

        scene.reduced = true;
        scene.capsule.set_reduced_motion(true);
        scene.receive(Update::State(VoiceState::Listening));
        scene.receive(Update::Transcript("Без анимации".into()));
        assert_eq!(frame(&mut scene), 255);
        scene.receive(Update::State(VoiceState::Thinking));
        assert_eq!(frame(&mut scene), 0);
    }

    #[test]
    #[ignore = "captures the Windows capsule renderer"]
    fn capture_capsule_motion_frames() {
        let destination = std::path::PathBuf::from(std::env::var_os("LEX_CAPSULE_FRAMES").unwrap());
        let mut scene = ProductionScene::new(false).unwrap();
        scene.reduced = false;
        scene.capsule.set_reduced_motion(false);
        let save_frame = |scene: &ProductionScene, name: &str| {
            let width = scene.layout.width;
            let height = scene.layout.height;
            let mut image = format!("P6\n{width} {height}\n255\n").into_bytes();
            for pixel in &scene.layout.pixels {
                let background = u16::from(255 - pixel.alpha);
                for channel in [pixel.red, pixel.green, pixel.blue] {
                    image.push((u16::from(channel) + 34 * background / 255) as u8);
                }
            }
            std::fs::write(destination.join(format!("{name}.ppm")), image).unwrap();
            assert!(scene
                .layout
                .pixels
                .iter()
                .all(|pixel| { pixel.red == pixel.green && pixel.green == pixel.blue }));
        };
        let record = std::env::var_os("LEX_CAPSULE_RECORD_FRAMES").is_some();
        let sequence = std::cell::Cell::new(0);
        let frame = |scene: &mut ProductionScene, name: &str, ms: u64| {
            let record_stage = record
                && matches!(
                    name,
                    "idle"
                        | "listening-silence"
                        | "listening-level"
                        | "scan"
                        | "scan-complete"
                        | "scan-release"
                        | "contour"
                        | "contour-next"
                        | "speaking-silence"
                        | "speaking-level"
                        | "interruption-to-listening"
                        | "fullscreen-enter"
                        | "fullscreen-curtain"
                        | "fullscreen-expand"
                        | "fullscreen-linger"
                        | "fullscreen-reverse"
                        | "fullscreen-collapse"
                        | "fullscreen-wake-reveal"
                        | "fullscreen-auto-speaking"
                        | "fullscreen-auto-interrupt"
                        | "fullscreen-dialogue-return"
                        | "fullscreen-ptt-reveal"
                        | "fullscreen-expanded-speaking"
                        | "fullscreen-expanded-interrupt"
                        | "fullscreen-exit"
                );
            let mut durations = Vec::new();
            let mut preparation = Vec::new();
            let mut surface_submit = Vec::new();
            for _ in (0..=ms).step_by(8) {
                std::thread::sleep(Duration::from_millis(8));
                let start = Instant::now();
                scene.window.request_redraw();
                scene.update(start);
                let mut submission = None;
                scene.draw(start, Some(&mut submission)).unwrap();
                if let Some(submission) = submission {
                    preparation.push((submission.start - start).as_micros());
                    surface_submit.push((submission.end - submission.start).as_micros());
                }
                durations.push(start.elapsed().as_micros());
                if record_stage {
                    let index = sequence.get();
                    save_frame(scene, &format!("motion-{index:05}"));
                    sequence.set(index + 1);
                }
            }
            if matches!(name, "contour" | "contour-next") {
                println!(
                    "capsule_frame_samples {name} prepare_us={preparation:?} submit_us={surface_submit:?} total_us={durations:?}",
                );
            }
            durations.sort_unstable();
            let percentile = |p: usize| durations[(durations.len() * p).div_ceil(100) - 1];
            println!(
                "capsule_frame {name} n={} p50_us={} p95_us={}",
                durations.len(),
                percentile(50),
                percentile(95),
            );
            save_frame(scene, name);
        };

        let assert_settled = |scene: &ProductionScene, target: Pose| {
            assert!(scene.morph.target == target);
            let rendered = scene.pose.unwrap();
            assert!((rendered.width - target.width).abs() < 0.5);
            assert!((rendered.height - target.height).abs() < 0.5);
            assert!((rendered.top() - target.top()).abs() < 0.2);
        };
        scene.next_poll = Instant::now() + Duration::from_secs(30);
        scene.test_pointer(100., 90.);
        scene.fullscreen = false;
        frame(&mut scene, "idle", 0);
        let width = scene.layout.width as usize;
        let mid = width / 2;
        let dpi = scene.layout.render_dpi as usize;
        let px = |dip| dip * dpi / 96;
        let white_core = |scene: &ProductionScene, xs: std::ops::Range<usize>| {
            let mut bounds = (usize::MAX, usize::MAX, 0, 0);
            for y in px(14)..px(40) {
                for x in xs.clone() {
                    if scene.layout.pixels[y * width + x].red >= 241 {
                        bounds.0 = bounds.0.min(x);
                        bounds.1 = bounds.1.min(y);
                        bounds.2 = bounds.2.max(x);
                        bounds.3 = bounds.3.max(y);
                    }
                }
            }
            (bounds.0 <= bounds.2).then_some(bounds)
        };
        let left_eye = white_core(&scene, mid - px(42)..mid - px(6)).expect("left white eye");
        let right_eye = white_core(&scene, mid + px(6)..mid + px(42)).expect("right white eye");
        assert!(white_core(&scene, mid - px(6)..mid + px(6)).is_none());
        let dimensions = |(left, top, right, bottom)| (right - left + 1, bottom - top + 1);
        let (left_width, left_height) = dimensions(left_eye);
        let (right_width, right_height) = dimensions(right_eye);
        assert!(left_width.abs_diff(right_width) <= 2);
        assert!(left_height.abs_diff(right_height) <= 1);
        assert!(left_eye.1.abs_diff(right_eye.1) <= 1);
        for (eye_width, eye_height) in [(left_width, left_height), (right_width, right_height)] {
            assert!((px(18)..=px(21)).contains(&eye_width));
            assert!(eye_height >= px(4));
            assert!(eye_width >= 3 * eye_height);
        }
        scene.fullscreen = true;
        frame(&mut scene, "fullscreen-enter", 16);
        assert!(scene.morph.target == Pose::MINIMAL);
        frame(&mut scene, "fullscreen-curtain", 520);
        assert_settled(&scene, Pose::MINIMAL);
        assert_eq!(scene.capsule.get_face_opacity(), 0.);
        assert_eq!(scene.capsule.get_display_opacity(), 0.);

        scene.test_pointer(0., 2.);
        frame(&mut scene, "fullscreen-expand", 480);
        assert_settled(&scene, Pose::HOVER);
        scene.test_pointer(100., 90.);
        frame(&mut scene, "fullscreen-linger", 0);
        assert!(scene.morph.target == Pose::IDLE);
        // The body stays visible during the delay before its target becomes the curtain.
        scene.curtain_until = Some(Instant::now());
        frame(&mut scene, "fullscreen-collapse", 16);
        assert!(scene.morph.target == Pose::MINIMAL);
        scene.test_pointer(0., 2.);
        frame(&mut scene, "fullscreen-reverse", 48);
        assert!(scene.morph.target == Pose::HOVER);
        scene.test_pointer(100., 90.);
        frame(&mut scene, "fullscreen-collapse", 680);
        assert_settled(&scene, Pose::MINIMAL);

        scene.receive(Update::State(VoiceState::Wake));
        frame(&mut scene, "fullscreen-wake-reveal", 40);
        assert!(scene.morph.target == Pose::ACTIVE);
        assert!(!scene.hover);
        assert!(scene.keyboard.is_none());
        scene.receive(Update::State(VoiceState::Speaking));
        scene.receive(Update::PlaybackLevel(0.7));
        frame(&mut scene, "fullscreen-auto-speaking", 32);
        assert!(scene.morph.target == Pose::ACTIVE);
        assert!(scene.capsule.get_speaking());
        scene.receive(Update::State(VoiceState::Listening));
        frame(&mut scene, "fullscreen-auto-interrupt", 40);
        assert_eq!(scene.capsule.get_playback(), 0.);
        assert!(scene.capsule.get_listening());
        assert!(scene.morph.target == Pose::ACTIVE);
        scene.receive(Update::State(VoiceState::Idle));
        frame(&mut scene, "fullscreen-dialogue-return", 520);
        assert_settled(&scene, Pose::MINIMAL);

        scene.receive(Update::State(VoiceState::Listening));
        frame(&mut scene, "fullscreen-ptt-reveal", 40);
        assert!(scene.morph.target == Pose::ACTIVE);
        assert!(!scene.hover);
        assert!(scene.keyboard.is_none());

        scene.test_pointer(0., 2.);
        frame(&mut scene, "fullscreen-expand", 480);
        scene.receive(Update::State(VoiceState::Speaking));
        scene.receive(Update::PlaybackLevel(0.7));
        frame(&mut scene, "fullscreen-expanded-speaking", 32);
        assert!(scene.morph.target == Pose::ACTIVE);
        assert!(scene.pose.unwrap().width > Pose::MINIMAL.width);
        assert!(scene.capsule.get_playback() > 0.);
        scene.receive(Update::State(VoiceState::Listening));
        frame(&mut scene, "fullscreen-expanded-interrupt", 40);
        assert_eq!(scene.capsule.get_playback(), 0.);
        assert!(scene.capsule.get_listening());
        assert!(scene.morph.target == Pose::ACTIVE);
        assert!(scene.pose.unwrap().width > Pose::MINIMAL.width);
        scene.receive(Update::State(VoiceState::Idle));
        scene.fullscreen = false;
        scene.test_pointer(100., 90.);
        frame(&mut scene, "fullscreen-exit", 480);
        assert_settled(&scene, Pose::IDLE);
        scene.pointer_override = None;
        // Keep the capture independent of the actual foreground window.
        // Capture hover geometry with the real renderer without moving the desktop pointer.
        let hover = Pose::HOVER;
        scene.pose = Some(hover);
        scene.capsule.set_face_y(hover.face_y());
        scene.capsule.set_face_open(hover.morph);
        scene.window.request_redraw();
        scene.draw(Instant::now(), None).unwrap();
        save_frame(&scene, "idle-hover");
        scene.pose = None;
        assert_eq!(scene.capsule.get_audio(), 0.);
        assert_eq!(scene.capsule.get_playback(), 0.);
        assert_eq!(scene.capsule.get_scan_opacity(), 0.);
        assert!(scene.capsule.get_thinking() < 0.);

        // Keep the gaze stable during the pixel comparisons even if the mouse moves.
        scene.test_pointer(100., 90.);
        scene.receive(Update::State(VoiceState::Listening));
        scene.receive(Update::PlaybackLevel(1.));
        frame(&mut scene, "listening-silence", 260);
        assert!(scene.capsule.get_listening());
        assert!(scene.capsule.get_status_text().is_empty());
        assert_eq!(scene.capsule.get_audio(), 0.);
        assert_eq!(scene.capsule.get_playback(), 0.);
        scene.receive(Update::Audio(0.75));
        frame(&mut scene, "listening-level", 24);
        assert!(scene.capsule.get_audio() > 0.35);
        assert_eq!(scene.capsule.get_playback(), 0.);

        scene.receive(Update::State(VoiceState::Recognizing));
        frame(&mut scene, "scan", 16);
        assert!(!scene.capsule.get_listening());
        assert!((0. ..1.).contains(&scene.capsule.get_scan_opacity()));
        assert_eq!(scene.capsule.get_audio(), 0.);
        frame(&mut scene, "scan-complete", 320);
        assert_eq!(scene.capsule.get_scan_opacity(), 0.);
        let mid_scan = Instant::now();
        scene.state_started = mid_scan - SCAN_TIME / 2;
        scene.update(mid_scan);
        scene.window.request_redraw();
        scene.draw(mid_scan, None).unwrap();
        assert!((scene.capsule.get_scan_opacity() - 1.).abs() < 0.01);
        let scan_center = |x: usize| {
            let bright_rows: Vec<_> = (px(14)..px(40))
                .filter(|&y| scene.layout.pixels[y * width + x].red >= 96)
                .collect();
            assert!(!bright_rows.is_empty());
            assert!(bright_rows.len() <= px(2) + 1);
            assert!(bright_rows.windows(2).all(|rows| rows[1] == rows[0] + 1));
            (bright_rows[0] + bright_rows[bright_rows.len() - 1]) / 2
        };
        let line_y = scan_center(mid);
        assert!(scan_center(mid - px(3)).abs_diff(line_y) <= 1);
        assert!(scan_center(mid + px(3)).abs_diff(line_y) <= 1);
        for xs in [mid - px(46)..mid - px(6), mid + px(6)..mid + px(46)] {
            let (_, top, _, bottom) = white_core(&scene, xs).expect("white eye during scan");
            assert!(line_y.abs_diff((top + bottom) / 2) <= 1);
        }
        let line = |x: usize| scene.layout.pixels[line_y * width + x].red;
        assert!(line(mid - px(59)) < line(mid - px(45)) && line(mid - px(45)) < line(mid));
        assert!(line(mid + px(59)) < line(mid + px(45)) && line(mid + px(45)) < line(mid));
        save_frame(&scene, "scan-active");
        if std::env::var_os("LEX_CAPSULE_CAPTURE_DESKTOP").is_some() {
            std::fs::write(
                destination.join("scan-window.txt"),
                scene.overlay.hwnd().to_string(),
            )
            .unwrap();
            // Hold the submitted frame for an external desktop screenshot.
            std::thread::sleep(Duration::from_secs(3));
        }

        scene.receive(Update::State(VoiceState::Thinking));
        let fade_began = Instant::now();
        scene.update(fade_began);
        assert_eq!(scene.capsule.get_scan_opacity(), 1.);
        frame(&mut scene, "scan-release", 80);
        frame(&mut scene, "contour", 120);
        assert_eq!(scene.capsule.get_scan_opacity(), 0.);
        let first_pulse = scene.capsule.get_thinking();
        frame(&mut scene, "contour-next", 100);
        assert!(scene.capsule.get_thinking() > first_pulse);

        scene.receive(Update::State(VoiceState::Speaking));
        scene.receive(Update::Audio(1.));
        frame(&mut scene, "speaking-silence", 230);
        assert_eq!(scene.capsule.get_audio(), 0.);
        assert_eq!(scene.capsule.get_playback(), 0.);
        assert!(scene.capsule.get_thinking() < 0.);
        scene.receive(Update::PlaybackLevel(0.85));
        frame(&mut scene, "speaking-level", 24);
        assert!(scene.capsule.get_playback() > 0.35);
        assert!(scene.capsule.get_speaking());
        if record {
            scene.receive(Update::State(VoiceState::Listening));
            scene.receive(Update::Audio(0.8));
            frame(&mut scene, "interruption-to-listening", 150);
            assert!(!scene.capsule.get_speaking());
            assert_eq!(scene.capsule.get_playback(), 0.);
            scene.receive(Update::State(VoiceState::Speaking));
            scene.receive(Update::PlaybackLevel(0.85));
        }
        assert!(scene.capsule.get_status_text().is_empty());
        scene.receive(Update::Result(VoiceState::Cancelled, "Отменено".into()));
        scene.receive(Update::PlaybackLevel(0.85));
        frame(&mut scene, "cancelled", 220);
        assert!(!scene.capsule.get_speaking());
        assert_eq!(scene.capsule.get_status_text().as_str(), "Отмена");
        assert!(scene.capsule.get_notice_text().is_empty());
        assert_eq!(scene.capsule.get_playback(), 0.);
        assert!(scene.capsule.get_thinking() < 0.);
        assert_eq!(scene.capsule.get_scan_opacity(), 0.);

        let (actions, clicks) = std::sync::mpsc::channel();
        scene.actions = Some(actions);
        scene.fullscreen = false;
        scene.next_poll = Instant::now() + Duration::from_secs(20);
        scene.receive(Update::State(VoiceState::Listening));
        frame(&mut scene, "cancel-hit-target", 250);
        let pose = scene.pose.unwrap();
        let (left, top) = pose.cancel_origin();
        scene.test_pointer(left + 12., top + 12.);
        frame(&mut scene, "cancel-hover", 160);
        assert!(scene.capsule.get_cancel_opacity() > 0.95);
        scene.test_pointer(100., 90.);
        frame(&mut scene, "cancel-hover-leave", 240);
        assert!(scene.capsule.get_cancel_opacity() < 0.05);
        let scale = scene.layout.render_dpi as f32 / 96.;
        let hwnd = HWND(scene.overlay.hwnd());
        let click = |x: f32, y: f32| {
            use windows::Win32::{
                Foundation::{LPARAM, WPARAM},
                UI::WindowsAndMessaging::{SendMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP},
            };
            let x = ((SIZE.0 as f32 / 2. + x) * scale).round() as isize;
            let y = (y * scale).round() as isize;
            let position = LPARAM(x | (y << 16));
            // Deliver client coordinates through the overlay's window procedure.
            unsafe {
                SendMessageW(hwnd, WM_LBUTTONDOWN, WPARAM(1), position);
                SendMessageW(hwnd, WM_LBUTTONUP, WPARAM(0), position);
            }
        };
        click(left - 2., top + 12.);
        scene.update(Instant::now());
        assert!(clicks.try_recv().is_err());
        click(left + 2., top + 2.);
        scene.update(Instant::now());
        assert!(matches!(
            clicks.try_recv(),
            Ok(crate::CapsuleAction::Cancel)
        ));
        println!(
            "capsule_cancel_hit dpi={} hit=true outside=false",
            scene.layout.render_dpi
        );

        scene.receive(Update::State(VoiceState::Speaking));
        scene.keyboard = Some(KeyboardSession {
            previous: HWND(0),
            control: 4,
        });
        scene.request_control(4, Instant::now());
        assert!(scene.keyboard.is_none());
        assert!(scene.pending_control.is_none());
        assert!(matches!(
            clicks.try_recv(),
            Ok(crate::CapsuleAction::Cancel)
        ));
        // Send the actual global-shortcut notification through the Win32 window
        // procedure in both presentation modes. Neither action enters focus.
        use windows::Win32::{
            Foundation::{LPARAM, WPARAM},
            UI::WindowsAndMessaging::{SendMessageW, WM_HOTKEY},
        };
        for fullscreen in [false, true] {
            scene.fullscreen = fullscreen;
            scene.receive(Update::State(VoiceState::Speaking));
            unsafe {
                SendMessageW(hwnd, WM_HOTKEY, WPARAM(1), LPARAM(0));
            }
            scene.update(Instant::now());
            assert!(scene.keyboard.is_none());
            assert!(scene.pending_control.is_none());
            assert!(matches!(
                clicks.try_recv(),
                Ok(crate::CapsuleAction::Cancel)
            ));
        }
        scene.fullscreen = false;
        println!("capsule_keyboard_cancel immediate=true");

        scene.receive(Update::State(VoiceState::Idle));
        scene.receive(Update::Warning("Нет озвучивания".into()));
        frame(&mut scene, "error", 350);
        assert_eq!(scene.capsule.get_phase(), 7);
        assert_eq!(scene.capsule.get_status_text().as_str(), "Нет озвучивания");

        scene.reduced = true;
        scene.capsule.set_reduced_motion(true);
        scene.receive(Update::State(VoiceState::Recognizing));
        frame(&mut scene, "scan-reduced", 0);
        assert_eq!(scene.capsule.get_scan_opacity(), 0.52);
        scene.receive(Update::State(VoiceState::Thinking));
        frame(&mut scene, "contour-reduced", 0);
        let static_pulse = scene.capsule.get_thinking();
        frame(&mut scene, "contour-reduced-next", 32);
        assert_eq!(static_pulse, -1.);
        assert_eq!(scene.capsule.get_thinking(), static_pulse);
        scene.reduced = false;
        scene.capsule.set_reduced_motion(false);

        let original = scene.monitor;
        if let Some(other) = monitors()
            .unwrap()
            .into_iter()
            .find(|monitor| !monitor.same_display(original))
        {
            for (monitor, name) in [(other, "other-monitor"), (original, "original-monitor")] {
                let dpi = monitor.effective_dpi().unwrap_or(scene.layout.windows_dpi);
                scene.layout =
                    Layout::at_dpi(monitor, dpi, scene.render_dpi_override, &scene.window, SIZE)
                        .unwrap();
                scene.monitor = monitor;
                frame(&mut scene, name, 0);
                assert_eq!(scene.layout.origin.y, monitor.top);
                assert_eq!(
                    scene.layout.origin.x,
                    monitor.left + (monitor.right - monitor.left - scene.layout.width as i32) / 2
                );
                println!(
                    "{name}: Windows DPI {dpi}, render DPI {}",
                    scene.layout.render_dpi
                );
            }
        }

        scene.receive(Update::State(VoiceState::Listening));
        scene.receive(Update::Transcript("Лекс, почему стейк белый?".into()));
        frame(&mut scene, "opening", 32);
        frame(&mut scene, "dictation", 400);
        let one_line = scene.capsule.get_transcript_height();
        scene.receive(Update::Transcript(
            "Лекс, почему снег белый и почему отдельные кристаллы льда остаются прозрачными?"
                .into(),
        ));
        frame(&mut scene, "dictation-long", 360);
        assert!(scene.capsule.get_transcript_height() > one_line);
        scene.receive(Update::State(VoiceState::Recognizing));
        scene.receive(Update::Transcript("Лекс, почему стейк белый?".into()));
        scene.receive(Update::FinalTranscript("Лекс, почему снег белый?".into()));
        frame(&mut scene, "correction", 32);
        frame(&mut scene, "corrected", 560);
        scene.receive(Update::State(VoiceState::Thinking));
        frame(&mut scene, "thinking", 440);
        scene.receive(Update::Answer(
            "Снег выглядит белым, потому что кристаллы льда рассеивают свет.".into(),
        ));
        frame(&mut scene, "merge", 48);
        scene.receive(Update::State(VoiceState::Idle));
        frame(&mut scene, "answer", 750);
        assert!(scene.capsule.get_answer_opacity() > 0.95);
        let body = Body::new(scene.pose.unwrap());
        assert!(body.width <= Pose::EXPANDED.width + 1.);
        assert!(body.height <= Pose::EXPANDED.height + 1.);
        assert!(scene.capsule.get_transcript_y() > body.top + body.height);
        assert!(scene.capsule.get_answer_width() > body.width * 2.);
        scene.receive(Update::State(VoiceState::Listening));
        scene.receive(Update::Transcript("Повторный запрос".into()));
        frame(&mut scene, "interrupted", 260);
        assert_eq!(scene.capsule.get_answer_opacity(), 0.);
        assert_eq!(
            scene.capsule.get_transcript_text().as_str(),
            "Повторный запрос"
        );
        scene.reduced = true;
        scene.capsule.set_reduced_motion(true);
        scene.receive(Update::State(VoiceState::Thinking));
        scene.receive(Update::Answer("Снег рассеивает все цвета света.".into()));
        frame(&mut scene, "reduced", 0);

        assert_eq!(scene.capsule.get_answer_opacity(), 1.);
        assert_eq!(scene.capsule.get_answer_width(), 356.);
    }

    #[test]
    fn level_smoothing_uses_elapsed_time_and_clears_stale_samples() {
        let start = Instant::now();
        let mut rapid = Level::default();
        let mut sparse = Level::default();
        for level in [&mut rapid, &mut sparse] {
            level.set(0.8, start);
            level.sample(true, false, start);
        }
        rapid.sample(true, false, start + FRAME);
        let rapid_value = rapid.sample(true, false, start + FRAME * 2);
        let sparse_value = sparse.sample(true, false, start + FRAME * 2);
        assert!((rapid_value - sparse_value).abs() < 0.001);
        assert_eq!(sparse.sample(true, true, start + LEVEL_TIMEOUT), 0.);
        assert_eq!(rapid.sample(false, false, start + FRAME * 3), 0.);
        assert_eq!(rapid.sample(true, true, start + FRAME * 4), 0.);
    }

    #[test]
    fn fast_recognition_fades_from_the_last_drawn_frame_across_state_changes() {
        let start = Instant::now();
        let sample_at = Duration::from_millis(100);
        let transition = start + Duration::from_millis(125);
        let mut scan = ScanGlow::default();
        let before = scan.sample(VoiceState::Recognizing, sample_at, start + sample_at, false);
        assert!((0. ..1.).contains(&before));

        assert_eq!(
            scan.sample(VoiceState::Thinking, Duration::ZERO, transition, false),
            before
        );
        let mut previous = before;
        for (i, state) in [
            VoiceState::Thinking,
            VoiceState::Executing,
            VoiceState::Idle,
        ]
        .into_iter()
        .enumerate()
        {
            let elapsed = FAST * (i as u32 + 1) / 4;
            let opacity = scan.sample(state, Duration::ZERO, transition + elapsed, false);
            assert!(opacity > 0. && opacity < previous);
            previous = opacity;
        }
        assert_eq!(
            scan.sample(VoiceState::Idle, Duration::ZERO, transition + FAST, false),
            0.
        );
        assert!(scan.release.is_none());
    }

    #[test]
    fn scan_respects_reduced_motion_and_stops_immediately_on_cancel() {
        let now = Instant::now();
        let mut scan = ScanGlow::default();
        assert_eq!(
            scan.sample(VoiceState::Recognizing, Duration::ZERO, now, true),
            0.52
        );
        assert_eq!(
            scan.sample(VoiceState::Thinking, Duration::ZERO, now, true),
            0.
        );
        scan.sample(VoiceState::Recognizing, SCAN_TIME / 2, now, false);
        assert_eq!(
            scan.sample(VoiceState::Thinking, Duration::ZERO, now, false),
            1.
        );
        assert_eq!(
            scan.sample(VoiceState::Cancelled, Duration::ZERO, now, false),
            0.
        );
        assert_eq!(
            scan.sample(VoiceState::Idle, Duration::ZERO, now, false),
            0.
        );
        assert!(scan.release.is_none());
    }

    #[test]
    fn eyes_track_smoothly_within_a_small_range_and_respect_reduced_motion() {
        let now = Instant::now();
        let mut eyes = Eyes::new(now);
        let pointer = Some((400., -200.));
        let (x, y, height) = eyes.sample(pointer, now + FRAME, false);
        assert!(x > 0. && x < EYE_GAZE_X);
        assert!(y < 0. && y > -EYE_GAZE_Y);
        assert_eq!(height, 1.);
        eyes.react(now + FRAME, 0.35);
        let (x, y, height) = eyes.sample(pointer, now + FRAME + EYE_REACTION_TIME / 2, false);
        assert!((0. ..=EYE_GAZE_X).contains(&x));
        assert!((-EYE_GAZE_Y..=0.).contains(&y));
        assert!((height - 0.35).abs() < 0.01);
        assert_eq!(
            eyes.sample(pointer, now + FRAME + EYE_REACTION_TIME, true),
            (0., 0., 1.)
        );
        assert!(!eyes.running());
    }

    #[test]
    fn fullscreen_curtain_tracks_display_without_suppressing_voice_activation() {
        for state in [
            VoiceState::Wake,
            VoiceState::Listening,
            VoiceState::Recognizing,
            VoiceState::Thinking,
            VoiceState::Speaking,
            VoiceState::Executing,
        ] {
            assert!(voice_active(state));
            assert!(!show_curtain(true, voice_active(state), false));
        }
        for state in [
            VoiceState::Idle,
            VoiceState::Cancelled,
            VoiceState::Error,
            VoiceState::Success,
        ] {
            assert!(!voice_active(state));
            assert!(show_curtain(true, voice_active(state), false));
            assert!(!show_curtain(true, voice_active(state), true));
            assert!(!show_curtain(false, voice_active(state), false));
        }
    }

    #[test]
    fn cancel_target_routes_a_click_inside_the_capsule() {
        for pose in [Pose::ACTIVE, Pose::EXPANDED] {
            let (left, top) = pose.cancel_origin();
            for (x, y) in [(0.5, 0.5), (23.5, 0.5), (12., 12.), (4., 23.)] {
                assert_eq!(pose.control_at(left + x, top + y, false, true), 4);
            }
            assert!(left > pose.width / 4.);
            assert_eq!(pose.control_at(left - 1., top + 12., false, true), -1);
            assert_eq!(pose.control_at(left + 23.5, top + 23.5, false, true), -1);
            assert_eq!(pose.control_at(left + 12., top + 12., false, false), -1);
        }
    }

    #[test]
    fn idle_blink_only_requests_animation_during_a_blink() {
        let now = Instant::now();
        let mut eyes = Eyes::new(now);
        eyes.blink_if_idle(now, true);
        assert!(!eyes.running());
        let blink = now + Duration::from_millis(7100);
        eyes.blink_if_idle(blink, true);
        assert!(eyes.running());
        let (_, _, height) = eyes.sample(None, blink + BLINK_TIME / 2, false);
        assert!(height < 0.3);
        eyes.blink_if_idle(blink + BLINK_TIME / 2, false);
        assert_eq!(eyes.sample(None, blink + BLINK_TIME, true).2, 1.);
    }

    #[test]
    fn a_release_only_activates_the_original_control() {
        assert_eq!(matching_control(1, 1), 1);
        assert_eq!(matching_control(-1, 1), -1);
        assert_eq!(matching_control(1, 2), -1);
        assert_eq!(matching_control(1, -1), -1);
    }

    #[test]
    fn morph_retargets_from_displayed_size_and_uses_same_contour_for_input() {
        let start = Instant::now();
        let mut morph = Morph::new(start);
        morph.retarget(Pose::EXPANDED, start, false);
        let mid = start + Duration::from_millis(32);
        morph.advance(mid, false);
        let pose = morph.sample(mid);
        let traversed_width =
            (pose.width - Pose::IDLE.width) / (Pose::EXPANDED.width - Pose::IDLE.width);
        let traversed_height =
            (pose.height - Pose::IDLE.height) / (Pose::EXPANDED.height - Pose::IDLE.height);
        assert!(traversed_width > traversed_height && traversed_height > 0.);
        morph.retarget(Pose::MINIMAL, mid, false);
        assert_eq!(morph.sample(mid).width, pose.width);
        assert_eq!(morph.sample(mid).height, pose.height);
        let body = Body::new(pose);
        assert!(body.contains(0., body.top + body.height / 2.));
        assert!(!body.contains(0., body.top + body.height + 1.));
        morph.retarget(Pose::MINIMAL, mid, true);
        assert_eq!(morph.sample(mid).width, Pose::MINIMAL.width);
        assert_eq!(morph.sample(mid).height, Pose::MINIMAL.height);
        assert!(!morph.running(mid));
    }

    #[test]
    fn production_contour_is_symmetric_in_every_voice_state() {
        for pose in [
            Pose::IDLE,
            Pose::HOVER,
            Pose::MINIMAL,
            Pose::ACTIVE,
            Pose::EXPANDED,
        ] {
            let body = Body::new(pose);
            assert_eq!(body.top, pose.top());
            assert_eq!(body.radius * 2., body.height);
            assert_eq!(body.half_width(body.height / 2.), body.width / 2.);
            assert!(body.half_width(0.) < body.half_width(body.height / 2.));
            assert_eq!(body.half_width(0.), body.half_width(body.height));
        }
        let detached = Body::new(Pose::ACTIVE);
        let width = 256;
        let center = width / 2;
        let mut pixels = vec![PremultipliedRgbaColor::default(); width * 200];
        detached.composite(&mut pixels, width as u32, 1.);
        let outline = pixels[detached.top as usize * width + center];
        let fill = pixels[(detached.top + detached.height / 2.) as usize * width + center];
        assert_eq!((fill.red, fill.green, fill.blue), (6, 6, 6));
        assert_eq!(outline.red, outline.green);
        assert_eq!(outline.green, outline.blue);
        assert!(outline.red > fill.red);
        assert_eq!(pixels[0].alpha, 0);
        let beyond_rim = (detached.top as usize + detached.radius as usize) * width
            + center
            + detached.width as usize / 2
            + 2;
        let quiet = pixels[beyond_rim];
        let lit = Body {
            thinking: 0.,
            ..detached
        };
        let mut lit_pixels = vec![PremultipliedRgbaColor::default(); width * 200];
        lit.composite(&mut lit_pixels, width as u32, 1.);
        let glow = lit_pixels[beyond_rim];
        assert!(glow.red > quiet.red && glow.red <= glow.alpha);
        let above_rim = (detached.top as usize - 2) * width + center;
        let unlit_top = lit_pixels[above_rim].red;
        lit_pixels.fill(PremultipliedRgbaColor::default());
        Body {
            thinking: 0.25,
            ..detached
        }
        .composite(&mut lit_pixels, width as u32, 1.);
        assert!(lit_pixels[beyond_rim].red < glow.red);
        assert!(lit_pixels[above_rim].red > unlit_top);
        assert_eq!(lit_pixels[0].alpha, 0);
    }

    #[test]
    fn morph_reverses_without_a_jump() {
        let start = Instant::now();
        let mut motion = Morph::new(start);
        motion.retarget(Pose::EXPANDED, start, false);
        let midpoint = start + NORMAL / 2;
        for elapsed in (16..=128).step_by(16) {
            motion.advance(start + Duration::from_millis(elapsed), false);
        }
        let before = motion.sample(midpoint);
        assert!(before.width > Pose::IDLE.width && before.width < Pose::EXPANDED.width);
        motion.retarget(Pose::IDLE, midpoint, false);
        assert!(motion.sample(midpoint) == before);
        for elapsed in (16..=1600).step_by(16) {
            motion.advance(midpoint + Duration::from_millis(elapsed), false);
        }
        assert!(motion.sample(midpoint + Duration::from_secs(2)) == Pose::IDLE);
        motion.retarget(Pose::MINIMAL, midpoint + FAST, true);
        assert!(motion.sample(midpoint + FAST) == Pose::MINIMAL);
    }
}
