use std::{
    collections::HashMap,
    mem::size_of,
    time::{Duration, Instant},
};

use lex_core::config::PerformanceMode;
use lex_llm::EngineSettings;
use serde::Serialize;
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{FILETIME, RECT},
        Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL},
        System::{Performance::*, Threading::GetSystemTimes},
        UI::WindowsAndMessaging::{
            GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowRect,
            GetWindowThreadProcessId, IsIconic,
        },
    },
};

pub const SAMPLE_PERIOD: Duration = Duration::from_secs(2);

pub const MODES: [PerformanceMode; 4] = [
    PerformanceMode::Auto,
    PerformanceMode::Eco,
    PerformanceMode::Balanced,
    PerformanceMode::Performance,
];

pub fn name(mode: PerformanceMode) -> &'static str {
    match mode {
        PerformanceMode::Auto => "Auto",
        PerformanceMode::Eco => "Eco",
        PerformanceMode::Balanced => "Balanced",
        PerformanceMode::Performance => "Performance",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    Eco,
    Balanced,
    Performance,
}

impl Profile {
    pub fn engine(self) -> EngineSettings {
        match self {
            Self::Eco => EngineSettings {
                threads: 2,
                context: 2048,
                gpu_layers: 0,
                background: true,
            },
            Self::Balanced => EngineSettings {
                threads: 4,
                context: 3072,
                gpu_layers: 24,
                background: true,
            },
            Self::Performance => EngineSettings::default(),
        }
    }

    pub fn max_tokens(self) -> u32 {
        match self {
            Self::Eco => 96,
            Self::Balanced => 128,
            Self::Performance => 160,
        }
    }

    fn idle_limit(self) -> Option<Duration> {
        match self {
            Self::Eco => Some(Duration::from_secs(90)),
            Self::Balanced => Some(Duration::from_secs(300)),
            Self::Performance => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ModelDecision {
    Keep,
    Load,
    Release,
}

pub(crate) struct ModelResidency {
    replay: bool,
    prewarm: bool,
    idle_since: Option<Instant>,
}

impl ModelResidency {
    pub fn new(replay: bool) -> Self {
        Self {
            replay,
            prewarm: true,
            idle_since: None,
        }
    }

    pub fn mode_changed(&mut self) {
        self.prewarm = true;
        self.reset_idle();
    }

    pub fn reset_idle(&mut self) {
        self.idle_since = None;
    }

    pub fn loading_started(&mut self) {
        self.prewarm = false;
    }

    pub fn decide(
        &mut self,
        now: Instant,
        desired: Profile,
        resident: Option<Profile>,
        busy: bool,
        requested: bool,
    ) -> ModelDecision {
        if self.replay {
            return ModelDecision::Load;
        }
        if busy || requested || resident.is_none() {
            self.reset_idle();
        }
        if !busy && !requested {
            if let Some(resident) = resident {
                let idle = self.idle_since.get_or_insert(now);
                let under_pressure = desired == Profile::Eco && resident != Profile::Eco;
                if under_pressure
                    || desired
                        .idle_limit()
                        .is_some_and(|limit| now.saturating_duration_since(*idle) >= limit)
                {
                    self.prewarm = false;
                    return ModelDecision::Release;
                }
            }
        }
        if requested || desired == Profile::Performance || (self.prewarm && desired != Profile::Eco)
        {
            ModelDecision::Load
        } else {
            ModelDecision::Keep
        }
    }
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct Load {
    pub(crate) cpu: Option<f64>,
    pub(crate) gpu: Option<f64>,
    pub(crate) dedicated_gpu_bytes: Option<u64>,
    fullscreen: bool,
}

impl Load {
    fn high(self) -> bool {
        self.fullscreen
            || self.cpu.is_some_and(|value| value >= 83.0)
            || self.gpu.is_some_and(|value| value >= 82.0)
    }

    fn quiet(self) -> bool {
        !self.fullscreen
            && self.cpu.is_none_or(|value| value < 68.0)
            && self.gpu.is_none_or(|value| value < 65.0)
    }
}

pub struct Policy {
    pub mode: PerformanceMode,
    auto: Profile,
    streak: u8,
}

impl Policy {
    pub fn new(mode: PerformanceMode, initial: Load) -> Self {
        let auto = if initial.high() {
            Profile::Eco
        } else {
            Profile::Balanced
        };
        Self {
            mode,
            auto,
            streak: 0,
        }
    }

    pub fn profile(&self) -> Profile {
        match self.mode {
            PerformanceMode::Auto => self.auto,
            PerformanceMode::Eco => Profile::Eco,
            PerformanceMode::Balanced => Profile::Balanced,
            PerformanceMode::Performance => Profile::Performance,
        }
    }

    pub fn update(&mut self, load: Load) {
        let relevant = match self.auto {
            Profile::Eco => load.quiet(),
            _ => load.high(),
        };
        self.streak = if relevant {
            self.streak.saturating_add(1)
        } else {
            0
        };
        if self.auto != Profile::Eco && (load.fullscreen || self.streak >= 2) {
            self.auto = Profile::Eco;
            self.streak = 0;
        } else if self.auto == Profile::Eco && self.streak >= 4 {
            self.auto = Profile::Balanced;
            self.streak = 0;
        }
    }
}

pub struct Monitor {
    cpu: Option<(u64, u64)>,
    gpu: Option<GpuCounter>,
    next: Instant,
}

impl Monitor {
    pub fn new() -> Self {
        Self {
            cpu: cpu_times(),
            gpu: GpuCounter::new(),
            next: Instant::now() + SAMPLE_PERIOD,
        }
    }

    pub fn initial(&self) -> Load {
        Load {
            fullscreen: fullscreen(),
            ..Load::default()
        }
    }

    pub fn sample(&mut self, now: Instant, model_pid: Option<u32>) -> Option<Load> {
        if now < self.next {
            return None;
        }
        self.next = now + SAMPLE_PERIOD;
        let current = cpu_times();
        let cpu = self
            .cpu
            .zip(current)
            .and_then(|((old_idle, old_total), (idle, total))| {
                let elapsed = total.checked_sub(old_total)?;
                let idle = idle.checked_sub(old_idle)?;
                (elapsed > 0)
                    .then_some(100.0 * elapsed.saturating_sub(idle) as f64 / elapsed as f64)
            });
        self.cpu = current;
        let (gpu, dedicated_gpu_bytes) = self
            .gpu
            .as_mut()
            .map_or((None, None), |gpu| gpu.sample(model_pid));
        Some(Load {
            cpu,
            gpu,
            dedicated_gpu_bytes,
            fullscreen: fullscreen(),
        })
    }
}

fn cpu_times() -> Option<(u64, u64)> {
    fn ticks(time: FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }
    let (mut idle, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    unsafe {
        GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)).ok()?;
    }
    Some((ticks(idle), ticks(kernel) + ticks(user)))
}

pub(crate) fn fullscreen() -> bool {
    unsafe {
        let window = GetForegroundWindow();
        if window.0 == 0 || window == GetShellWindow() || IsIconic(window).as_bool() {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(window, Some(&mut pid));
        if pid == std::process::id() {
            return false;
        }
        let mut class = [0u16; 64];
        let length = GetClassNameW(window, &mut class).max(0) as usize;
        let class = String::from_utf16_lossy(&class[..length]);
        if matches!(
            class.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
        ) {
            return false;
        }
        let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let mut rect = RECT::default();
        if monitor.0 == 0
            || !GetMonitorInfoW(monitor, &mut info).as_bool()
            || GetWindowRect(window, &mut rect).is_err()
        {
            return false;
        }
        let screen = info.rcMonitor;
        (rect.left - screen.left).abs() <= 12
            && (rect.top - screen.top).abs() <= 12
            && (rect.right - screen.right).abs() <= 12
            && (rect.bottom - screen.bottom).abs() <= 12
    }
}

struct GpuCounter {
    query: isize,
    utilization: isize,
    dedicated_memory: Option<isize>,
    buffer: Vec<u64>,
}

impl GpuCounter {
    fn new() -> Option<Self> {
        let mut query = 0;
        let mut utilization = 0;
        let mut dedicated_memory = 0;
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) != 0 {
                return None;
            }
            if PdhAddEnglishCounterW(
                query,
                w!(r"\GPU Engine(*)\Utilization Percentage"),
                0,
                &mut utilization,
            ) != 0
                || PdhCollectQueryData(query) != 0
            {
                PdhCloseQuery(query);
                return None;
            }
        }
        let has_dedicated_memory = unsafe {
            PdhAddEnglishCounterW(
                query,
                w!(r"\GPU Adapter Memory(*)\Dedicated Usage"),
                0,
                &mut dedicated_memory,
            ) == 0
        };
        Some(Self {
            query,
            utilization,
            dedicated_memory: has_dedicated_memory.then_some(dedicated_memory),
            buffer: Vec::new(),
        })
    }

    fn sample(&mut self, model_pid: Option<u32>) -> (Option<f64>, Option<u64>) {
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return (None, None);
        }
        let load = self.utilization(model_pid);
        let memory = self.dedicated_memory.and_then(|counter| {
            // pdh.h: the 0.54 bindings omit the NOSCALE and NOCAP100 flags.
            self.items(counter, PDH_FMT(PDH_FMT_LARGE.0 | 0x1000 | 0x8000))?
                .iter()
                .filter(|item| item.FmtValue.CStatus <= 1)
                .filter_map(|item| {
                    u64::try_from(unsafe { item.FmtValue.Anonymous.largeValue }).ok()
                })
                .reduce(u64::saturating_add)
        });
        (load, memory)
    }

    fn items(&mut self, counter: isize, format: PDH_FMT) -> Option<&[PDH_FMT_COUNTERVALUE_ITEM_W]> {
        unsafe {
            let (mut bytes, mut count) = (0, 0);
            if PdhGetFormattedCounterArrayW(counter, format, &mut bytes, &mut count, None)
                != PDH_MORE_DATA
                || bytes > 8 * 1024 * 1024
            {
                return None;
            }
            self.buffer
                .resize((bytes as usize).div_ceil(size_of::<u64>()), 0);
            let raw = self
                .buffer
                .as_mut_ptr()
                .cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            if PdhGetFormattedCounterArrayW(counter, format, &mut bytes, &mut count, Some(raw)) != 0
                || count as usize
                    > self.buffer.len() * size_of::<u64>()
                        / size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>()
            {
                return None;
            }
            // PDH owns the layout within our aligned buffer, including its terminated instance names.
            Some(std::slice::from_raw_parts(raw, count as usize))
        }
    }

    fn utilization(&mut self, model_pid: Option<u32>) -> Option<f64> {
        let items = self.items(self.utilization, PDH_FMT_DOUBLE)?;
        unsafe {
            let mut engines = HashMap::<String, f64>::new();
            for item in items {
                if item.FmtValue.CStatus > 1 || item.szName.is_null() {
                    continue;
                }
                let Ok(name) = item.szName.to_string() else {
                    continue;
                };
                let Some((pid, engine)) = name
                    .strip_prefix("pid_")
                    .and_then(|part| part.split_once('_'))
                else {
                    continue;
                };
                if pid
                    .parse::<u32>()
                    .ok()
                    .is_some_and(|pid| Some(pid) == model_pid)
                {
                    continue;
                }
                if engine.contains("engtype_3D") || engine.contains("engtype_Compute") {
                    *engines.entry(engine.into()).or_default() +=
                        item.FmtValue.Anonymous.doubleValue;
                }
            }
            engines
                .values()
                .copied()
                .reduce(f64::max)
                .map(|value| value.clamp(0., 100.))
        }
    }
}

impl Drop for GpuCounter {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn auto_uses_hysteresis_and_manual_modes_override_it() {
        let mut policy = Policy::new(PerformanceMode::Auto, Load::default());
        let busy = Load {
            gpu: Some(90.),
            ..Load::default()
        };
        policy.update(busy);
        assert_eq!(policy.profile(), Profile::Balanced);
        policy.update(busy);
        assert_eq!(policy.profile(), Profile::Eco);
        for _ in 0..3 {
            policy.update(Load::default());
        }
        assert_eq!(policy.profile(), Profile::Eco);
        policy.update(Load::default());
        assert_eq!(policy.profile(), Profile::Balanced);
        policy.update(Load {
            fullscreen: true,
            ..Load::default()
        });
        assert_eq!(policy.profile(), Profile::Eco);
        policy.mode = PerformanceMode::Performance;
        assert_eq!(policy.profile(), Profile::Performance);
    }

    #[test]
    fn eco_stays_cold_until_requested_and_does_not_reload_after_idle_release() {
        let start = Instant::now();
        let mut model = ModelResidency::new(false);
        assert_eq!(
            model.decide(start, Profile::Eco, None, false, false),
            ModelDecision::Keep
        );
        assert_eq!(
            model.decide(start, Profile::Eco, None, true, true),
            ModelDecision::Load
        );
        model.loading_started();
        assert_eq!(
            model.decide(start, Profile::Eco, Some(Profile::Eco), false, false),
            ModelDecision::Keep
        );
        assert_eq!(
            model.decide(
                start + Duration::from_secs(90),
                Profile::Eco,
                Some(Profile::Eco),
                false,
                false
            ),
            ModelDecision::Release
        );
        assert_eq!(
            model.decide(start, Profile::Balanced, None, false, false),
            ModelDecision::Keep
        );
        model.mode_changed();
        assert_eq!(
            model.decide(start, Profile::Balanced, None, false, false),
            ModelDecision::Load
        );
    }

    #[test]
    fn active_consumers_protect_the_engine_and_performance_and_replay_keep_warm() {
        let start = Instant::now();
        let later = start + Duration::from_secs(300);
        let mut model = ModelResidency::new(false);
        model.loading_started();
        assert_eq!(
            model.decide(
                start,
                Profile::Balanced,
                Some(Profile::Balanced),
                false,
                false
            ),
            ModelDecision::Keep
        );
        assert_eq!(
            model.decide(later, Profile::Eco, Some(Profile::Balanced), true, false),
            ModelDecision::Keep
        );
        assert_eq!(
            model.decide(later, Profile::Eco, Some(Profile::Balanced), false, true),
            ModelDecision::Load
        );
        assert_eq!(
            model.decide(later, Profile::Eco, Some(Profile::Balanced), false, false),
            ModelDecision::Release
        );
        assert_eq!(
            model.decide(start, Profile::Performance, None, false, false),
            ModelDecision::Load
        );
        assert_eq!(
            model.decide(
                later,
                Profile::Performance,
                Some(Profile::Performance),
                false,
                false
            ),
            ModelDecision::Load
        );
        let mut replay = ModelResidency::new(true);
        assert_eq!(
            replay.decide(start, Profile::Eco, None, false, false),
            ModelDecision::Load
        );
    }

    #[test]
    fn balanced_waits_five_idle_minutes_after_the_last_request() {
        let start = Instant::now();
        let profile = Profile::Balanced;
        let mut model = ModelResidency::new(false);
        assert_eq!(
            model.decide(start, profile, None, false, false),
            ModelDecision::Load
        );
        model.loading_started();
        model.decide(start, profile, Some(profile), false, false);
        let resumed = start + Duration::from_secs(299);
        assert_eq!(
            model.decide(resumed, profile, Some(profile), true, false),
            ModelDecision::Keep
        );
        assert_eq!(
            model.decide(resumed, profile, Some(profile), false, false),
            ModelDecision::Keep
        );
        assert_eq!(
            model.decide(
                resumed + Duration::from_secs(300),
                profile,
                Some(profile),
                false,
                false,
            ),
            ModelDecision::Release
        );
    }
}
