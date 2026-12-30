#![deny(unsafe_op_in_unsafe_fn)]

mod design;
pub mod face;
mod feedback;
mod lyrics;
mod media;
pub use media::{
    current_music, music_meter_peak, next_music, previous_music, repeat_music, seek_music,
    set_music_meter_visible, shuffle_music, take_music_notice, toggle_music, Music, MusicRepeat,
    MUSIC_ARTWORK_SIDE,
};
pub mod motion;
mod production;
mod spectrum;
mod text_motion;
pub mod typography;
mod volume;
mod win;

use std::{
    error::Error,
    io,
    path::Path,
    sync::mpsc::{self, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use design::{Capsule, CapsulePlatform, HEIGHT, WIDTH};
use slint::{
    platform::{
        self,
        software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType},
        WindowAdapter, WindowEvent,
    },
    ComponentHandle, LogicalSize, PhysicalSize,
};
use std::rc::Rc;
use win::{Overlay, Surface};
use windows::Win32::Foundation::POINT;

pub use win::Monitor;

pub fn benchmark(monitor: usize, dpi: Option<u32>, duration: Duration) -> SceneResult<()> {
    benchmark_with_frame_timings(monitor, dpi, duration, None)
}

pub fn benchmark_with_frame_timings(
    monitor: usize,
    dpi: Option<u32>,
    duration: Duration,
    frame_timings: Option<&Path>,
) -> SceneResult<()> {
    production::run_benchmark(monitor, dpi, duration, frame_timings)
}

pub fn monitors() -> windows::core::Result<Vec<Monitor>> {
    win::enable_per_monitor_dpi()?;
    win::monitors()
}

pub const FRAME: Duration = Duration::from_nanos(16_666_667);

type SceneResult<T> = Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    Idle,
    Wake,
    Listening,
    Recognizing,
    Thinking,
    Executing,
    Speaking,
    Success,
    Error,
    Cancelled,
}

impl VoiceState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Wake => "wake",
            Self::Recognizing => "recognizing",
            Self::Executing => "executing",
            Self::Success => "success",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Listening => "listening",
            Self::Thinking => "thinking",
            Self::Speaking => "speaking",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum CapsuleAction {
    Command,
    Dictate,
    Write,
    Tools,
    Cancel,
}

enum Update {
    State(VoiceState),
    Audio(f32),
    PlaybackLevel(f32),
    Result(VoiceState, String),
    Warning(String),
    Transcript(String),
    FinalTranscript(String),
    Answer(String),
    Visualizer(bool),
    Display(String),
    Track(Option<media::Track>),
    Lyrics(String, lyrics::Reply),
    Volume(Option<u8>),
    Exit,
}

pub struct VoiceCapsule {
    updates: Option<Sender<Update>>,
    worker: Option<JoinHandle<()>>,
    actions: mpsc::Receiver<CapsuleAction>,
}

impl VoiceCapsule {
    pub fn start(reduced_motion: bool) -> io::Result<Self> {
        let (updates, states) = mpsc::channel();
        let (actions, action_rx) = mpsc::channel();
        let (ready, startup) = mpsc::sync_channel(1);
        let media_updates = updates.clone();
        let worker = thread::Builder::new()
            .name("lex-capsule".into())
            .spawn(move || {
                let mut scene = match production::ProductionScene::new(reduced_motion) {
                    Ok(scene) => scene,
                    Err(error) => {
                        let _ = ready.send(Err(io::Error::other(error.to_string())));
                        return;
                    }
                };
                if ready.send(Ok(())).is_ok() {
                    if let Err(error) = scene.follow(states, media_updates, actions) {
                        eprintln!("LEX Native capsule: {error}");
                    }
                }
            })?;
        let capsule = Self {
            updates: Some(updates),
            actions: action_rx,
            worker: Some(worker),
        };
        startup
            .recv()
            .map_err(|_| io::Error::other("capsule stopped during startup"))??;
        Ok(capsule)
    }

    pub fn set_state(&self, state: VoiceState) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::State(state));
        }
    }
}

impl VoiceCapsule {
    pub fn take_action(&self) -> Option<CapsuleAction> {
        self.actions.try_recv().ok()
    }

    pub fn set_level(&self, level: f32) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::Audio(level));
        }
    }

    pub fn playback_level(&self, level: f32) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::PlaybackLevel(level));
        }
    }

    pub fn display(&self, device: &str) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::Display(device.to_owned()));
        }
    }

    pub fn visualizer(&self, enabled: bool) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::Visualizer(enabled));
        }
    }

    pub fn transcript(&self, text: &str) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::Transcript(text.chars().take(220).collect()));
        }
    }

    pub fn final_transcript(&self, text: &str) {
        if let Some(updates) = &self.updates {
            let _ = updates.send(Update::FinalTranscript(text.chars().take(220).collect()));
        }
    }

    /// Preview the actual streamed answer. The full reply stays in the workspace.
    pub fn answer(&self, text: &str) {
        if let Some(updates) = &self.updates {
            let answer = text.trim_start().chars().take(12_000).collect();
            let _ = updates.send(Update::Answer(answer));
        }
    }

    /// Brief high-priority warning; preserves the normal answer underneath.
    pub fn show_warning(&self, text: &str) {
        if let Some(updates) = &self.updates {
            let short = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let _ = updates.send(Update::Warning(short.chars().take(180).collect()));
        }
    }

    pub fn show_result(&self, state: VoiceState, text: &str) {
        if let Some(updates) = &self.updates {
            let short = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let _ = updates.send(Update::Result(state, short.chars().take(180).collect()));
        }
    }
}

impl Drop for VoiceCapsule {
    fn drop(&mut self) {
        if let Some(updates) = self.updates.take() {
            let _ = updates.send(Update::Exit);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub struct Scene {
    window: Rc<MinimalSoftwareWindow>,
    capsule: Capsule,
    overlay: Overlay,
    monitor: Monitor,
    layout: Layout,
    dpi: Option<u32>,
    reduced_motion: bool,
    state: VoiceState,
    next_pose: Instant,
    blink_delays: std::iter::Cycle<std::array::IntoIter<u64, 4>>,
    alternate: bool,
}

impl Scene {
    pub fn new(monitor_number: usize, dpi: Option<u32>, reduced_motion: bool) -> SceneResult<Self> {
        let monitor = *monitors()?
            .get(monitor_number.checked_sub(1).ok_or("no such monitor")?)
            .ok_or("no such monitor")?;
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(CapsulePlatform(window.clone())))?;
        let capsule = Capsule::new()?;
        capsule.set_reduced_motion(reduced_motion);
        capsule.show()?;
        let overlay = Overlay::new(monitor)?;
        let mut layout = Layout::new(&overlay, monitor, dpi, &window, (WIDTH, HEIGHT))?;
        platform::update_timers_and_animations();
        layout.draw(&window, &overlay, None, None)?;
        overlay.show();
        Ok(Self {
            window,
            capsule,
            overlay,
            monitor,
            layout,
            dpi,
            reduced_motion,
            state: VoiceState::Idle,
            next_pose: Instant::now() + Duration::from_millis(1250),
            blink_delays: [3100, 4900, 3700, 5400].into_iter().cycle(),
            alternate: false,
        })
    }

    pub fn pump(&mut self) -> SceneResult<bool> {
        if !Overlay::dispatch_messages() {
            return Ok(false);
        }
        if Overlay::display_changed() {
            if let Some(current) = self.monitor.current()? {
                if current.left != self.monitor.left
                    || current.right != self.monitor.right
                    || current.top != self.monitor.top
                {
                    self.overlay.position_on(current)?;
                }
                self.monitor = current;
                self.layout = Layout::new(
                    &self.overlay,
                    self.monitor,
                    self.dpi,
                    &self.window,
                    (WIDTH, HEIGHT),
                )?;
            }
        }
        platform::update_timers_and_animations();
        Ok(true)
    }

    pub fn set_state(&mut self, state: VoiceState, now: Instant) {
        if self.state == state {
            return;
        }
        self.state = state;
        self.alternate = false;
        let (lid, gaze, delay_ms) = match state {
            VoiceState::Idle => (11.0, 0.0, 1250),
            VoiceState::Wake | VoiceState::Listening => (15.0, 0.0, 0),
            VoiceState::Recognizing | VoiceState::Executing => (8.0, 0.0, 0),
            VoiceState::Success | VoiceState::Error | VoiceState::Cancelled => (10.0, 0.0, 0),
            VoiceState::Thinking => (7.0, -3.0, 520),
            VoiceState::Speaking => (12.0, 0.0, 320),
        };
        self.capsule.set_lid(lid);
        self.capsule
            .set_gaze(if self.reduced_motion { 0.0 } else { gaze });
        self.next_pose = now + Duration::from_millis(delay_ms);
    }

    pub fn animate(&mut self, now: Instant) {
        if self.reduced_motion || now < self.next_pose {
            return;
        }
        let delay_ms = match self.state {
            VoiceState::Idle => {
                self.capsule
                    .set_lid(if self.alternate { 11.0 } else { 2.0 });
                if self.alternate {
                    self.blink_delays.next().expect("cyclic delays")
                } else {
                    95
                }
            }
            VoiceState::Wake
            | VoiceState::Listening
            | VoiceState::Recognizing
            | VoiceState::Executing
            | VoiceState::Success
            | VoiceState::Error
            | VoiceState::Cancelled => return,
            VoiceState::Thinking => {
                self.capsule
                    .set_gaze(if self.alternate { -3.0 } else { 3.0 });
                520
            }
            VoiceState::Speaking => {
                self.capsule
                    .set_lid(if self.alternate { 12.0 } else { 9.0 });
                320
            }
        };
        self.alternate = !self.alternate;
        self.next_pose = now + Duration::from_millis(delay_ms);
    }

    pub fn draw(&mut self) -> SceneResult<bool> {
        self.layout.draw(&self.window, &self.overlay, None, None)
    }

    pub fn active(&self) -> bool {
        self.window.has_active_animations()
    }

    pub fn diagnostics(&self, event: &str) -> serde_json::Value {
        self.layout.diagnostics(&self.overlay, self.monitor, event)
    }
}

struct SurfaceSubmission {
    start: Instant,
    end: Instant,
}

struct Layout {
    surface: Surface,
    pixels: Vec<PremultipliedRgbaColor>,
    origin: POINT,
    width: u32,
    height: u32,
    windows_dpi: u32,
    render_dpi: u32,
}

impl Layout {
    fn new(
        overlay: &Overlay,
        monitor: Monitor,
        override_dpi: Option<u32>,
        window: &MinimalSoftwareWindow,
        size: (u32, u32),
    ) -> Result<Self, Box<dyn Error>> {
        Self::at_dpi(monitor, overlay.dpi(), override_dpi, window, size)
    }

    fn at_dpi(
        monitor: Monitor,
        windows_dpi: u32,
        override_dpi: Option<u32>,
        window: &MinimalSoftwareWindow,
        size: (u32, u32),
    ) -> Result<Self, Box<dyn Error>> {
        if windows_dpi == 0 {
            return Err("could not obtain the window DPI".into());
        }
        let render_dpi = override_dpi.unwrap_or(windows_dpi);
        let scale = render_dpi as f32 / 96.0;
        let width = (size.0 as f32 * scale).round() as u32;
        let height = (size.1 as f32 * scale).round() as u32;
        let origin = POINT {
            x: monitor.left + (monitor.right - monitor.left - width as i32) / 2,
            y: monitor.top,
        };
        window.dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        WindowAdapter::set_size(window, PhysicalSize::new(width, height).into());
        window.dispatch_event(WindowEvent::Resized {
            size: LogicalSize::new(width as f32 / scale, height as f32 / scale),
        });
        window.request_redraw();
        Ok(Self {
            surface: Surface::new(width, height)?,
            pixels: vec![PremultipliedRgbaColor::default(); (width * height) as usize],
            origin,
            width,
            height,
            windows_dpi,
            render_dpi,
        })
    }

    fn move_to(&mut self, monitor: Monitor, window: &MinimalSoftwareWindow) {
        self.origin = POINT {
            x: monitor.left + (monitor.right - monitor.left - self.width as i32) / 2,
            y: monitor.top,
        };
        window.request_redraw();
    }

    fn draw(
        &mut self,
        window: &MinimalSoftwareWindow,
        overlay: &Overlay,
        frame: Option<production::Frame<'_>>,
        submission: Option<&mut Option<SurfaceSubmission>>,
    ) -> Result<bool, Box<dyn Error>> {
        if !window.draw_if_needed(|renderer| {
            renderer.render(&mut self.pixels, self.width as usize);
        }) {
            return Ok(false);
        }
        let scale = self.render_dpi as f32 / 96.;
        if let Some(frame) = &frame {
            frame.body.composite(&mut self.pixels, self.width, scale);
            frame.animate_reply(&mut self.pixels, self.width, scale);
        }
        let labels = frame.as_ref().map(production::Frame::labels);
        let labels = labels.as_ref().map_or(&[][..], |labels| labels.as_slice());
        // BGRA copy, GDI labels and UpdateLayeredWindow are inside Surface::submit.
        let submit_started = submission.as_ref().map(|_| Instant::now());
        self.surface
            .submit(overlay, self.origin, &self.pixels, labels, scale)?;
        if let Some((sample, start)) = submission.zip(submit_started) {
            *sample = Some(SurfaceSubmission {
                start,
                end: Instant::now(),
            });
        }
        Ok(true)
    }

    fn diagnostics(&self, overlay: &Overlay, monitor: Monitor, event: &str) -> serde_json::Value {
        let alpha_at = |x, y| self.pixels[(y * self.width + x) as usize].alpha;
        serde_json::json!({
            "event": event, "hwnd": overlay.hwnd(), "monitor": monitor,
            "windows_dpi": self.windows_dpi, "render_dpi": self.render_dpi,
            "x": self.origin.x, "y": self.origin.y, "width": self.width, "height": self.height,
            "lower_corner_alpha": alpha_at(0, self.height - 1),
            "center_alpha": alpha_at(self.width / 2, self.height / 2),
        })
    }
}
