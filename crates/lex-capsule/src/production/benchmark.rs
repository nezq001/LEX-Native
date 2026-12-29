use std::{
    fs::File,
    io::{BufWriter, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::json;

use super::{monitors, Overlay, ProductionScene, SceneResult, Update, VoiceState};

#[derive(Serialize)]
struct FrameTiming {
    frame: usize,
    state: &'static str,
    submitted: bool,
    loop_start_ms: f64,
    update_start_ms: f64,
    draw_start_ms: f64,
    draw_end_ms: f64,
    submit_start_ms: Option<f64>,
    submit_end_ms: Option<f64>,
    sleep_deadline_ms: f64,
    sleep_start_ms: f64,
    sleep_end_ms: f64,
    submit_interval_ms: Option<f64>,
    update_ms: f64,
    render_ms: Option<f64>,
    submit_ms: Option<f64>,
    render_and_submit_ms: Option<f64>,
    sleep_requested_ms: f64,
    sleep_actual_ms: f64,
    sleep_overshoot_ms: f64,
}

fn milliseconds(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.
}

fn percentile(sorted: &[f64], fraction: f64) -> Option<f64> {
    let index = ((sorted.len() as f64 * fraction).ceil() as usize).saturating_sub(1);
    sorted.get(index).copied()
}

fn report(frames: &[FrameTiming]) {
    let sorted = |field: fn(&FrameTiming) -> Option<f64>| {
        let mut values: Vec<_> = frames.iter().filter_map(field).collect();
        values.sort_by(f64::total_cmp);
        values
    };
    let p95 = |field| percentile(&sorted(field), 0.95);
    let intervals = sorted(|frame| frame.submit_interval_ms);
    let fps = intervals.len() as f64 * 1000. / intervals.iter().sum::<f64>();
    let over_25_ms = intervals.iter().filter(|ms| **ms > 25.).count();
    println!(
        "{}",
        json!({
            "event": "benchmark", "scene": "production",
            "frame_attempts": frames.len(),
            "submitted_frames": frames.iter().filter(|frame| frame.submitted).count(), "fps": fps,
            "interval_p50_ms": percentile(&intervals, 0.50),
            "interval_p95_ms": percentile(&intervals, 0.95),
            "interval_p99_ms": percentile(&intervals, 0.99),
            "intervals_over_25_ms": over_25_ms,
            "render_and_submit_p95_ms": p95(|frame| frame.render_and_submit_ms),
            "update_p95_ms": p95(|frame| Some(frame.update_ms)),
            "render_p95_ms": p95(|frame| frame.render_ms),
            "submit_p95_ms": p95(|frame| frame.submit_ms),
            "sleep_requested_p95_ms": p95(|frame| Some(frame.sleep_requested_ms)),
            "sleep_actual_p95_ms": p95(|frame| Some(frame.sleep_actual_ms)),
            "sleep_overshoot_p95_ms": p95(|frame| Some(frame.sleep_overshoot_ms)),
        })
    );
}

pub(crate) fn run(
    monitor: usize,
    dpi: Option<u32>,
    duration: Duration,
    frame_timings: Option<&Path>,
) -> SceneResult<()> {
    let monitor = *monitors()?
        .get(monitor.checked_sub(1).ok_or("no such monitor")?)
        .ok_or("no such monitor")?;
    let mut scene = ProductionScene::on_monitor(monitor, dpi, false, false)?;
    println!(
        "{}",
        scene.layout.diagnostics(&scene.overlay, monitor, "ready")
    );

    let mut frames = Vec::new();
    let mut last_submit = None;
    let start = Instant::now();
    let mut phase = VoiceState::Idle;
    loop {
        let loop_start = Instant::now();
        if !Overlay::dispatch_messages() {
            break;
        }
        let now = Instant::now();
        let elapsed = now.duration_since(start);
        if elapsed >= duration {
            break;
        }
        let cycle_ms = elapsed.as_millis() % 1600;
        let next = match cycle_ms {
            0..=99 => VoiceState::Idle,
            100..=399 => VoiceState::Listening,
            400..=649 => VoiceState::Recognizing,
            650..=874 => VoiceState::Thinking,
            875..=1399 => VoiceState::Speaking,
            _ => VoiceState::Cancelled,
        };
        if phase != next {
            phase = next;
            scene.receive(Update::State(phase));
            match phase {
                VoiceState::Listening => {
                    scene.receive(Update::Transcript("Почему снег белый".into()));
                }
                VoiceState::Recognizing => {
                    scene.receive(Update::FinalTranscript("Почему снег белый?".into()));
                }
                VoiceState::Speaking => scene.receive(Update::Answer(
                    "Снег кажется белым, потому что кристаллы льда рассеивают свет.".into(),
                )),
                _ => {}
            }
        }
        let level = 0.35 + 0.25 * (cycle_ms as f32 * 0.04).sin();
        match phase {
            VoiceState::Listening => scene.receive(Update::Audio(level)),
            VoiceState::Speaking => scene.receive(Update::PlaybackLevel(level)),
            _ => {}
        }
        let frame_at = Instant::now();
        scene.update(frame_at);
        let draw_start = Instant::now();
        let mut submission = None;
        let submitted = scene.draw(frame_at, Some(&mut submission))?;
        let draw_end = Instant::now();

        let sleep_deadline = (now + scene.frame_pause(frame_at)).min(start + duration);
        let sleep_start = Instant::now();
        let requested_sleep = sleep_deadline.saturating_duration_since(sleep_start);
        thread::sleep(requested_sleep);
        let sleep_end = Instant::now();

        let from_start = |time: Instant| milliseconds(time.duration_since(start));
        let interval = submission.as_ref().and_then(|submit| {
            last_submit
                .replace(submit.end)
                .map(|previous| milliseconds(submit.end.duration_since(previous)))
        });
        let actual_sleep = sleep_end.duration_since(sleep_start);
        frames.push(FrameTiming {
            frame: frames.len(),
            state: phase.name(),
            submitted,
            loop_start_ms: from_start(loop_start),
            update_start_ms: from_start(frame_at),
            draw_start_ms: from_start(draw_start),
            draw_end_ms: from_start(draw_end),
            submit_start_ms: submission.as_ref().map(|submit| from_start(submit.start)),
            submit_end_ms: submission.as_ref().map(|submit| from_start(submit.end)),
            sleep_deadline_ms: from_start(sleep_deadline),
            sleep_start_ms: from_start(sleep_start),
            sleep_end_ms: from_start(sleep_end),
            submit_interval_ms: interval,
            update_ms: milliseconds(draw_start.duration_since(frame_at)),
            render_ms: submission
                .as_ref()
                .map(|submit| milliseconds(submit.start.duration_since(draw_start))),
            submit_ms: submission
                .as_ref()
                .map(|submit| milliseconds(submit.end.duration_since(submit.start))),
            render_and_submit_ms: submission
                .as_ref()
                .map(|submit| milliseconds(submit.end.duration_since(draw_start))),
            sleep_requested_ms: milliseconds(requested_sleep),
            sleep_actual_ms: milliseconds(actual_sleep),
            sleep_overshoot_ms: milliseconds(actual_sleep) - milliseconds(requested_sleep),
        });
    }

    if let Some(path) = frame_timings {
        let mut output = BufWriter::new(File::create(path)?);
        for frame in &frames {
            serde_json::to_writer(&mut output, frame)?;
            output.write_all(b"\n")?;
        }
        output.flush()?;
    }
    report(&frames);
    Ok(())
}
