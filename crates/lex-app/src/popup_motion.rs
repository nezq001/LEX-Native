use std::time::{Duration, Instant};
use windows::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{
            HiDpi::{
                SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            },
            WindowsAndMessaging::*,
        },
    },
};

pub(crate) const TIMER: usize = 2;

pub(crate) struct DpiScope(DPI_AWARENESS_CONTEXT);

impl DpiScope {
    pub(crate) fn enter() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for DpiScope {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

pub(crate) fn reduced_motion() -> bool {
    let mut animated = BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut animated as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    !animated.as_bool()
}

#[derive(Clone, Copy)]
pub(crate) struct Entrance {
    from: RECT,
    to: RECT,
    started: Instant,
    origin: f32,
    target: f32,
    duration: Duration,
    fold: Fold,
}

#[derive(Clone, Copy)]
struct Fold {
    height: i32,
    started: Instant,
    origin: f32,
    target: f32,
    duration: Duration,
}

impl Fold {
    fn sample(self, now: Instant) -> (f32, bool) {
        sample_progress(self.origin, self.target, self.started, self.duration, now)
    }
}

fn sample_progress(
    origin: f32,
    target: f32,
    started: Instant,
    duration: Duration,
    now: Instant,
) -> (f32, bool) {
    let elapsed = now.saturating_duration_since(started);
    if origin == target || elapsed >= duration {
        return (target, true);
    }
    let t = elapsed.as_secs_f32() / duration.as_secs_f32();
    (
        origin + (target - origin) * lex_capsule::motion::ease(t),
        false,
    )
}

impl Entrance {
    pub(crate) fn for_game_window(window: HWND) -> Option<Self> {
        Self::on_monitor(window, None, true)
    }

    pub(crate) fn for_popup(owner: HWND, compact: bool) -> Option<Self> {
        unsafe {
            let capsule = FindWindowW(w!("LexNativeSlintCapsule"), w!("LEX Native Capsule"));
            let mut rect = RECT::default();
            let anchored = capsule.0 != 0
                && IsWindowVisible(capsule).as_bool()
                && GetWindowRect(capsule, &mut rect).is_ok();
            let anchor = if anchored {
                capsule
            } else {
                let foreground = GetForegroundWindow();
                if foreground.0 == 0 {
                    owner
                } else {
                    foreground
                }
            };
            Self::on_monitor(anchor, anchored.then_some(rect), compact)
        }
    }

    fn on_monitor(anchor: HWND, capsule: Option<RECT>, compact: bool) -> Option<Self> {
        unsafe {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let monitor = MonitorFromWindow(anchor, MONITOR_DEFAULTTONEAREST);
            if !GetMonitorInfoW(monitor, &mut info).as_bool() {
                return None;
            }
            let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(anchor).max(96);
            Some(Self::in_work_area(info.rcWork, dpi, capsule, compact))
        }
    }

    fn in_work_area(work: RECT, dpi: u32, capsule: Option<RECT>, compact: bool) -> Self {
        let scale = dpi as f32 / 96.;
        let px = |value: f32| (value * scale).round() as i32;
        let margin = px(18.).min((work.right - work.left - 1) / 2);
        let width = px(if compact { 340. } else { 440. }).min(work.right - work.left - margin * 2);
        let height = px(if compact { 102. } else { 320. }).min(work.bottom - work.top);
        let x = if compact {
            work.right - margin - width
        } else {
            work.left + margin
        };
        let y = (work.top + px(84.)).min(work.bottom - height);
        let cx = capsule.map_or(x + width / 2, |r| r.left + (r.right - r.left) / 2);
        let from_width = px(210.).min(width);
        let from_left = (cx - from_width / 2).clamp(work.left, work.right - from_width);
        let from_height = px(if compact { 48. } else { 92. }).min(height);
        let from_top = (work.top + px(22.)).min(work.bottom - from_height);
        Self {
            from: RECT {
                left: from_left,
                top: from_top,
                right: from_left + from_width,
                bottom: from_top + from_height,
            },
            to: RECT {
                left: x,
                top: y,
                right: x + width,
                bottom: y + height,
            },
            started: Instant::now(),
            origin: 0.,
            target: 1.,
            duration: if capsule.is_none() || reduced_motion() {
                Duration::ZERO
            } else {
                lex_capsule::motion::NORMAL
            },
            fold: Fold {
                height: px(45.).min(height),
                started: Instant::now(),
                origin: 0.,
                target: 0.,
                duration: Duration::ZERO,
            },
        }
    }

    pub(crate) fn initial_bounds(&self) -> RECT {
        if self.duration.is_zero() {
            self.to
        } else {
            self.from
        }
    }

    pub(crate) fn relocate(&mut self, destination: Self) {
        if self.to != destination.to {
            *self = Self {
                target: 1.,
                origin: 1.,
                fold: Fold {
                    target: self.fold.target,
                    origin: self.fold.target,
                    ..destination.fold
                },
                ..destination
            };
        }
    }

    pub(crate) fn finish(&mut self) {
        self.duration = Duration::ZERO;
        self.fold.duration = Duration::ZERO;
    }

    pub(crate) fn folded(&self) -> bool {
        self.fold.target == 1.
    }

    pub(crate) fn set_folded(&mut self, folded: bool) {
        let duration = if reduced_motion() {
            Duration::ZERO
        } else {
            lex_capsule::motion::NORMAL
        };
        self.retarget_fold(folded, Instant::now(), duration);
    }

    fn retarget_fold(&mut self, folded: bool, now: Instant, duration: Duration) {
        self.fold.origin = self.fold.sample(now).0;
        self.fold.target = if folded { 1. } else { 0. };
        self.fold.started = now;
        self.fold.duration = duration;
    }

    fn sample(&self, now: Instant) -> (f32, bool) {
        sample_progress(self.origin, self.target, self.started, self.duration, now)
    }

    pub(crate) fn retarget(&mut self, target: f32) {
        if self.target != target {
            let now = Instant::now();
            self.origin = self.sample(now).0;
            self.target = target;
            self.started = now;
        }
    }

    pub(crate) fn apply(&self, window: HWND) -> bool {
        let now = Instant::now();
        let (amount, done) = self.sample(now);
        let (fold, fold_done) = self.fold.sample(now);
        let mix = |a, b, blend: f32| a + ((b - a) as f32 * blend).round() as i32;
        let x = mix(self.from.left, self.to.left, amount);
        let y = mix(self.from.top, self.to.top, amount);
        let width = mix(
            self.from.right - self.from.left,
            self.to.right - self.to.left,
            amount,
        );
        let height = mix(
            self.from.bottom - self.from.top,
            mix(self.to.bottom - self.to.top, self.fold.height, fold),
            amount,
        );
        unsafe {
            let _ = SetLayeredWindowAttributes(
                window,
                COLORREF(0),
                (amount * 255.).round() as u8,
                LWA_ALPHA,
            );
            let _ = SetWindowPos(window, HWND_TOPMOST, x, y, width, height, SWP_NOACTIVATE);
        }
        done && (fold_done || self.closing())
    }

    pub(crate) fn closing(&self) -> bool {
        self.target == 0.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires Windows desktop and real displays"]
    fn windows_context_popup_monitor_dpi() {
        let _dpi = DpiScope::enter();
        let monitors = lex_capsule::monitors().unwrap();
        assert!(!monitors.is_empty());
        struct TestCard(HWND);
        impl Drop for TestCard {
            fn drop(&mut self) {
                unsafe {
                    let _ = DestroyWindow(self.0);
                }
            }
        }
        let first = &monitors[0];
        let test_card = TestCard(unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                w!("STATIC"),
                w!("LEX test card"),
                WS_POPUP,
                first.left + 100,
                first.top + 100,
                200,
                100,
                None,
                None,
                None,
                None,
            )
        });
        assert_ne!(test_card.0 .0, 0);
        let mut previous: Option<Entrance> = None;
        for monitor in monitors {
            unsafe {
                let handle = CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    w!("STATIC"),
                    w!("LEX DPI QA"),
                    WS_POPUP,
                    monitor.left + 100,
                    monitor.top + 100,
                    180,
                    48,
                    None,
                    None,
                    None,
                    None,
                );
                assert_ne!(handle.0, 0);
                let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(handle);
                let mut capsule = RECT::default();
                let bounds_result = GetWindowRect(handle, &mut capsule);
                let display = MonitorFromWindow(handle, MONITOR_DEFAULTTONEAREST);
                let mut info = MONITORINFO {
                    cbSize: size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                let work_result = GetMonitorInfoW(display, &mut info);
                let card = Entrance::on_monitor(handle, Some(capsule), false);
                let notice = Entrance::on_monitor(handle, Some(capsule), true);
                let _ = DestroyWindow(handle);

                assert!(bounds_result.is_ok());
                assert!(work_result.as_bool());
                let work = info.rcWork;
                let card = card.unwrap();
                let notice = notice.unwrap();
                let px = |n: f32| (n * dpi as f32 / 96.).round() as i32;
                assert_eq!(card.to.right - card.to.left, px(440.));
                assert_eq!(notice.to.right - notice.to.left, px(340.));
                for bounds in [card.from, card.to, notice.from, notice.to] {
                    assert!(work.left <= bounds.left && bounds.right <= work.right);
                    assert!(work.top <= bounds.top && bounds.bottom <= work.bottom);
                }
                let mut moved = previous.unwrap_or(card);
                moved.relocate(card);
                moved.finish();
                assert!(moved.apply(test_card.0));
                let mut real = RECT::default();
                GetWindowRect(test_card.0, &mut real).unwrap();
                assert_eq!(real, card.to);
                assert_eq!(windows::Win32::UI::HiDpi::GetDpiForWindow(test_card.0), dpi);
                previous = Some(moved);
                println!(
                    "monitor origin {},{} dpi {} card width {}",
                    monitor.left,
                    monitor.top,
                    dpi,
                    card.to.right - card.to.left
                );
            }
        }
    }

    #[test]
    fn mixed_dpi_placement_stays_inside_work_area() {
        let work = RECT {
            left: -1920,
            top: -136,
            right: 0,
            bottom: 902,
        };
        let clipped_capsule = RECT {
            left: -2150,
            top: -150,
            right: -1880,
            bottom: -100,
        };
        let cases = [(96, 440, 340, 18), (120, 550, 425, 23), (144, 660, 510, 27)];
        for (dpi, web_width, notice_width, margin) in cases {
            let card = Entrance::in_work_area(work, dpi, Some(clipped_capsule), false);
            let notice = Entrance::in_work_area(work, dpi, Some(clipped_capsule), true);
            assert_eq!(card.to.right - card.to.left, web_width);
            assert_eq!(notice.to.right - notice.to.left, notice_width);
            assert_eq!(card.to.left, work.left + margin);
            assert_eq!(notice.to.right, work.right - margin);
            for bounds in [card.from, card.to, notice.from, notice.to] {
                assert!(work.left <= bounds.left && bounds.right <= work.right);
                assert!(work.top <= bounds.top && bounds.bottom <= work.bottom);
            }
        }
    }

    #[test]
    fn reversing_fold_continues_from_current_height_and_reduced_motion_jumps() {
        let area = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let mut motion = Entrance::in_work_area(area, 96, None, false);
        let now = Instant::now();
        let duration = Duration::from_millis(250);
        motion.retarget_fold(true, now, duration);
        let halfway = now + duration / 2;
        let partial = motion.fold.sample(halfway).0;
        assert!(partial > 0. && partial < 1.);
        motion.retarget_fold(false, halfway, duration);
        assert_eq!(motion.fold.sample(halfway).0, partial);
        assert_eq!(motion.fold.sample(halfway + duration), (0., true));
        motion.retarget_fold(true, halfway, Duration::ZERO);
        assert!(motion.folded());
        assert_eq!(motion.fold.sample(halfway), (1., true));
    }

    #[test]
    fn reduced_motion_starts_and_finishes_at_the_destination() {
        let from = RECT {
            left: 20,
            top: 30,
            right: 80,
            bottom: 60,
        };
        let to = RECT {
            left: 200,
            top: 250,
            right: 550,
            bottom: 430,
        };
        let now = Instant::now();
        let mut entrance = Entrance {
            from,
            to,
            started: now,
            origin: 0.,
            target: 1.,
            duration: Duration::ZERO,
            fold: Fold {
                height: 45,
                started: now,
                origin: 0.,
                target: 0.,
                duration: Duration::ZERO,
            },
        };
        assert_eq!(entrance.initial_bounds(), to);
        assert_eq!(entrance.sample(now), (1., true));
        entrance.retarget(0.);
        assert_eq!(entrance.sample(Instant::now()), (0., true));
    }
}
