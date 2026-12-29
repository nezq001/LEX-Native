use std::time::{Duration, Instant};

pub const FAST: Duration = Duration::from_millis(160);
pub const NORMAL: Duration = Duration::from_millis(260);
pub const POINTER_ENTER: Duration = Duration::from_millis(120);
pub const POINTER_LEAVE: Duration = Duration::from_millis(180);
pub const PRESS: Duration = Duration::from_millis(90);

/// Unit-mass damped spring with bounded time steps and interruptible targets.
pub struct Spring {
    pub value: f32,
    velocity: f32,
    target: f32,
    stiffness: f32,
    damping: f32,
}

impl Spring {
    pub fn new(value: f32, stiffness: f32, damping: f32) -> Self {
        Self {
            value,
            velocity: 0.,
            target: value,
            stiffness,
            damping,
        }
    }

    pub fn aim(&mut self, target: f32) {
        self.target = target;
    }

    pub fn tune(&mut self, stiffness: f32, damping: f32) {
        self.stiffness = stiffness;
        self.damping = damping;
    }

    pub fn kick(&mut self, velocity: f32) {
        self.velocity = velocity;
    }

    pub fn running(&self) -> bool {
        self.value != self.target || self.velocity != 0.
    }

    pub fn advance(&mut self, seconds: f32, reduced: bool) {
        if !self.running() {
            return;
        }
        if !reduced {
            let seconds = seconds.clamp(0., 1. / 30.);
            let steps = 4;
            let step = seconds / steps as f32;
            for _ in 0..steps {
                let acceleration =
                    -self.stiffness * (self.value - self.target) - self.damping * self.velocity;
                self.velocity += acceleration * step;
                self.value += self.velocity * step;
            }
            if (self.value - self.target).abs() >= 0.003 || self.velocity.abs() >= 0.03 {
                return;
            }
        }
        self.value = self.target;
        self.velocity = 0.;
    }
}

pub fn elapsed(now: Instant, previous: &mut Instant) -> f32 {
    let seconds = now
        .saturating_duration_since(*previous)
        .as_secs_f32()
        .min(1. / 30.);
    *previous = now;
    seconds
}

/// Replaces a status caption at the bottom of its fade, without hiding the
/// capsule itself or interrupting a transition when a newer status arrives.
pub(crate) struct Caption {
    text: String,
    opacity: Tween,
}

impl Caption {
    pub fn new(now: Instant) -> Self {
        Self {
            text: String::new(),
            opacity: Tween::new(now),
        }
    }

    pub fn update(&mut self, target: &str, now: Instant, reduced: bool) -> (&str, f32) {
        if reduced {
            if self.text != target {
                target.clone_into(&mut self.text);
            }
            self.opacity
                .retarget(!target.is_empty(), now, Duration::ZERO);
        } else {
            if self.text != target {
                self.opacity.retarget(false, now, PRESS);
            }
            if self.opacity.sample(now) == 0. && self.text != target {
                target.clone_into(&mut self.text);
            }
            if self.text == target {
                self.opacity
                    .retarget(!target.is_empty(), now, POINTER_ENTER);
            }
        }
        (&self.text, self.opacity.sample(now))
    }

    pub fn running(&self, now: Instant) -> bool {
        self.opacity.running(now)
    }
}

/// A reversible transition between zero and one.
pub struct Tween {
    origin: f32,
    target: f32,
    start: Instant,
    duration: Duration,
}

impl Tween {
    pub fn new(now: Instant) -> Self {
        Self {
            origin: 0.,
            target: 0.,
            start: now,
            duration: Duration::ZERO,
        }
    }

    pub fn running(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.start) < self.duration
    }

    pub fn sample(&self, now: Instant) -> f32 {
        if !self.running(now) {
            return self.target;
        }
        let fraction =
            now.saturating_duration_since(self.start).as_secs_f32() / self.duration.as_secs_f32();
        self.origin + (self.target - self.origin) * ease(fraction)
    }

    pub fn retarget(&mut self, active: bool, now: Instant, duration: Duration) {
        let target = if active { 1. } else { 0. };
        if self.target != target || duration.is_zero() && self.running(now) {
            self.origin = self.sample(now);
            self.target = target;
            self.start = now;
            self.duration = if self.origin == target {
                Duration::ZERO
            } else {
                duration
            };
        }
    }
}

pub fn ease(fraction: f32) -> f32 {
    let t = fraction.clamp(0., 1.);
    t * t * (3. - 2. * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_retargets_from_motion_and_has_no_work_at_rest() {
        let mut spring = Spring::new(0., 340., 28.);
        assert!(!spring.running());
        spring.aim(1.);
        spring.advance(0.016, false);
        let position = spring.value;
        assert!((0. ..1.).contains(&position));
        spring.aim(0.);
        assert_eq!(spring.value, position);
        spring.advance(0.001, false);
        assert!(spring.value > position);
        for _ in 0..180 {
            spring.advance(0.016, false);
        }
        assert!(!spring.running());
        assert_eq!(spring.value, 0.);
        spring.aim(1.);
        spring.advance(0., true);
        assert_eq!(spring.value, 1.);
        assert!(!spring.running());
    }

    #[test]
    fn caption_switches_only_at_zero_and_reverses_without_a_jump() {
        let start = Instant::now();
        let mut caption = Caption::new(start);
        assert_eq!(caption.update("Слушает", start, false), ("Слушает", 0.));
        let shown = start + POINTER_ENTER;
        assert_eq!(caption.update("Слушает", shown, false), ("Слушает", 1.));
        assert_eq!(caption.update("Думает", shown, false), ("Слушает", 1.));
        let midpoint = shown + PRESS / 2;
        assert_eq!(caption.update("Думает", midpoint, false), ("Слушает", 0.5));
        assert_eq!(caption.update("Слушает", midpoint, false), ("Слушает", 0.5));
        assert_eq!(caption.update("Готово", midpoint, false), ("Слушает", 0.5));
        assert_eq!(
            caption.update("Ошибка", midpoint + PRESS, false),
            ("Ошибка", 0.)
        );
        assert_eq!(caption.update("", midpoint + PRESS, true), ("", 0.));
        assert!(!caption.running(midpoint + PRESS));
    }

    #[test]
    fn press_releases_from_current_value_and_reduced_motion_snaps() {
        let start = Instant::now();
        let mut pressure = Tween::new(start);
        pressure.retarget(true, start, PRESS);
        let midpoint = start + PRESS / 2;
        let before = pressure.sample(midpoint);
        assert!(before > 0. && before < 1.);
        pressure.retarget(false, midpoint, POINTER_LEAVE);
        assert_eq!(pressure.sample(midpoint), before);
        assert_eq!(pressure.sample(midpoint + POINTER_LEAVE), 0.);
        pressure.retarget(true, midpoint + POINTER_LEAVE, Duration::ZERO);
        assert_eq!(pressure.sample(midpoint + POINTER_LEAVE), 1.);
    }
}
