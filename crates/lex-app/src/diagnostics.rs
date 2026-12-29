//! Local diagnostic journal and metric collection. No UI or performance policy ownership.
use crate::performance::{Load, Monitor, Profile};
use serde_json::{json, Value};
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) struct StreamDecision {
    pub first: bool,
    pub publish: bool,
}

pub(crate) struct Service {
    file: Option<File>,
    hud_voice_probe_pending: bool,
    monitor: Option<Monitor>,
    last_request: Option<(f64, u64)>,
    measured_turn: u64,
    streamed_turn: Option<(u64, Instant)>,
}

impl Service {
    pub(crate) fn open(path: Option<&Path>) -> io::Result<Self> {
        let file = path
            .map(|path| OpenOptions::new().write(true).create_new(true).open(path))
            .transpose()?;
        Ok(Self {
            hud_voice_probe_pending: file.is_some()
                && std::env::var_os("LEX_QA_HUD_VOICE_PROBE").is_some_and(|value| value == "1"),
            file,
            monitor: None,
            last_request: None,
            measured_turn: 0,
            streamed_turn: None,
        })
    }

    pub(crate) fn hud_voice_probe(
        &mut self,
        source: &str,
        text: &str,
        route: &str,
    ) -> io::Result<()> {
        if std::mem::take(&mut self.hud_voice_probe_pending) {
            self.event(json!({
                "event": "hud_voice_probe",
                "source": source,
                "transcript": text,
                "route": route,
            }))?;
        }
        Ok(())
    }

    pub(crate) fn qpc() -> Option<i64> {
        let mut counter = 0;
        // Preserve the clock used by existing PresentMon comparisons.
        unsafe { windows::Win32::System::Performance::QueryPerformanceCounter(&mut counter) }
            .ok()
            .map(|_| counter)
    }

    pub(crate) fn event(&mut self, event: Value) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            let mut event = event;
            event["epoch_ms"] = json!(SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64);
            if event.get("qpc").is_none() {
                event["qpc"] = json!(Self::qpc());
            }
            writeln!(file, "{event}")?;
        }
        Ok(())
    }

    // Initialize at the same startup phase as the previous standalone Monitor.
    pub(crate) fn start_monitor(&mut self) -> Load {
        let monitor = Monitor::new();
        let initial = monitor.initial();
        self.monitor = Some(monitor);
        initial
    }
    pub(crate) fn sample_load(&mut self, now: Instant, model_pid: Option<u32>) -> Option<Load> {
        self.monitor.as_mut()?.sample(now, model_pid)
    }
    pub(crate) fn request_started(&mut self, wait_ms: f64, input_tail_ms: u64) {
        self.last_request = Some((wait_ms, input_tail_ms));
    }
    pub(crate) fn measured_turn(&self) -> u64 {
        self.measured_turn
    }

    pub(crate) fn stream_decision(&self, turn: u64, now: Instant) -> StreamDecision {
        let first = self.streamed_turn.is_none_or(|(id, _)| id != turn);
        StreamDecision {
            first,
            publish: first || self.streamed_turn.is_some_and(|(_, at)| now >= at),
        }
    }
    pub(crate) fn stream_published(&mut self, turn: u64, now: Instant) {
        self.streamed_turn = Some((turn, now + Duration::from_millis(100)));
    }
    pub(crate) fn first_workspace_text(&mut self, text_us: u64) -> io::Result<()> {
        let wait_ms = self.last_request.map_or(0.0, |(wait, _)| wait);
        self.event(json!({"event":"first_workspace_text","first_text_ms":text_us as f64 / 1000.0,"model_wait_ms":wait_ms}))
    }
    pub(crate) fn first_response(
        &mut self,
        turn: u64,
        text_us: u64,
        audio_us: u64,
        profile: Option<Profile>,
    ) -> io::Result<()> {
        if turn != self.measured_turn {
            self.measured_turn = turn;
            if let Some((wait_ms, input_tail_ms)) = self.last_request.take() {
                self.event(json!({"event":"response_latency","profile":profile,
                    "first_text_ms":text_us as f64 / 1000.0,"first_audio_ms":audio_us as f64 / 1000.0,
                    "input_tail_ms":input_tail_ms,"model_wait_ms":wait_ms,
                    "end_of_voice_to_audio_ms":audio_us as f64 / 1000.0 + wait_ms + input_tail_ms as f64}))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_profile::TestProfile;

    fn rows(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn hud_voice_probe_records_only_one_armed_attempt() {
        let profile = TestProfile::new();
        let path = profile.path().join("hud-probe.jsonl");
        let mut service = Service::open(Some(&path)).unwrap();
        service.hud_voice_probe_pending = false;
        service
            .hud_voice_probe("wake", "before arming", "other")
            .unwrap();
        service.hud_voice_probe_pending = true;
        service
            .hud_voice_probe("wake", "Прочитай HUD", "hud")
            .unwrap();
        service
            .hud_voice_probe("wake", "second attempt", "other")
            .unwrap();
        let events = rows(&path);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "hud_voice_probe");
        assert_eq!(events[0]["transcript"], "Прочитай HUD");
        assert_eq!(events[0]["route"], "hud");
    }

    #[test]
    fn jsonl_keeps_events_and_adds_windows_clocks_without_overwriting_files() {
        let profile = TestProfile::new();
        let path = profile.path().join("diagnostics.jsonl");
        let mut service = Service::open(Some(&path)).unwrap();
        service.event(json!({"event":"first","value":123})).unwrap();
        service
            .event(json!({"event":"second","nested":{"ok":true},"qpc":42}))
            .unwrap();
        drop(service);
        let events = rows(&path);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "first");
        assert_eq!(events[0]["value"], 123);
        assert!(events[0]["epoch_ms"].as_u64().unwrap() > 0);
        assert!(events[0]["qpc"].as_i64().unwrap() > 0);
        assert_eq!(events[1]["nested"]["ok"], true);
        assert_eq!(events[1]["qpc"], 42);
        let before = std::fs::read(&path).unwrap();
        assert!(Service::open(Some(&path)).is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
    }

    #[test]
    fn stream_window_preserves_first_event_and_hundred_ms_throttle() {
        let mut service = Service::open(None).unwrap();
        let now = Instant::now();
        let decision = service.stream_decision(1, now);
        assert!(decision.first && decision.publish);
        service.stream_published(1, now);
        assert!(
            !service
                .stream_decision(1, now + Duration::from_millis(99))
                .publish
        );
        let decision = service.stream_decision(1, now + Duration::from_millis(100));
        assert!(!decision.first && decision.publish);
        assert!(service.stream_decision(2, now).first);
    }

    #[test]
    fn latency_schema_arithmetic_and_once_per_turn_are_preserved() {
        let profile = TestProfile::new();
        let path = profile.path().join("latency.jsonl");
        let mut service = Service::open(Some(&path)).unwrap();
        service.request_started(12.5, 180);
        service.first_workspace_text(450_000).unwrap();
        service
            .first_response(1, 450_000, 900_000, Some(Profile::Eco))
            .unwrap();
        service
            .first_response(1, 450_000, 900_000, Some(Profile::Eco))
            .unwrap();
        service.first_response(2, 1, 2, None).unwrap();
        assert_eq!(service.measured_turn(), 2);
        drop(service);
        let events = rows(&path);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["event"], "first_workspace_text");
        assert_eq!(events[0]["model_wait_ms"], 12.5);
        assert_eq!(events[1]["event"], "response_latency");
        assert_eq!(events[1]["profile"], "eco");
        assert_eq!(events[1]["first_text_ms"], 450.0);
        assert_eq!(events[1]["first_audio_ms"], 900.0);
        assert_eq!(events[1]["input_tail_ms"], 180);
        assert_eq!(events[1]["end_of_voice_to_audio_ms"], 1092.5);
    }

    #[test]
    fn disabled_logger_still_tracks_metrics_and_does_not_sample_before_start() {
        let mut service = Service::open(None).unwrap();
        service.request_started(0.0, 0);
        service.first_response(3, 20, 40, None).unwrap();
        service.event(json!({"event":"disabled"})).unwrap();
        assert_eq!(service.measured_turn(), 3);
        assert!(service.sample_load(Instant::now(), None).is_none());
        assert!(service.file.is_none());
    }

    #[test]
    fn io_errors_remain_visible_and_metric_state_is_not_retried() {
        let profile = TestProfile::new();
        let path = profile.path().join("read-only.jsonl");
        std::fs::write(&path, "").unwrap();
        let mut service = Service::open(None).unwrap();
        service.file = Some(File::open(&path).unwrap());
        service.request_started(5.0, 10);
        assert!(service.first_response(1, 20, 30, None).is_err());
        assert_eq!(service.measured_turn(), 1);
        assert!(service.first_response(1, 20, 30, None).is_ok());
        assert!(rows(&path).is_empty());
        assert!(Service::open(Some(&profile.path().join("missing/trace.jsonl"))).is_err());
    }

    #[test]
    #[ignore = "requires isolated Qwen/Piper assets, native Windows counters and output device"]
    fn windows_diagnostics_real_qwen_audio_and_load() -> lex_audio::AudioResult<()> {
        use crate::{
            dialogue::Chat,
            request_execution::{Request, Start},
        };
        let assets = std::path::PathBuf::from(std::env::var("LEX_MODEL_TEST_ASSETS")?);
        let model = std::fs::read_dir(assets.join("models/llm"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "gguf")
            })
            .ok_or_else(|| io::Error::other("Qwen fixture missing"))?;
        let piper = lex_audio::tts::Piper::open(
            &assets.join("runtime/piper/piper.exe"),
            &assets.join("models/piper/ru_RU-denis-medium.onnx"),
        )?;
        let profile = TestProfile::new();
        let path = profile.path().join("real-diagnostics.jsonl");
        let mut diagnostics = Service::open(Some(&path))?;
        diagnostics.start_monitor();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            let since = Instant::now();
            let mut execution = crate::request_execution::Service::new(
                crate::screen_service::Service::new(crate::perception::Resources {
                    assets: assets.clone(),
                    runtime: assets.join("runtime"),
                    backend: Some(lex_llm::Backend::Cpu),
                }),
            );
            execution.submit(Request {
                selection: None,
                writing_target: None,
                text: "Ответь одним коротким предложением: зачем человеку сон?".into(),
                since,
                input_tail_ms: 0,
            });
            let engine = lex_llm::Engine::start(
                &assets.join("runtime/llama/llama-server.exe"),
                &model,
                lex_llm::Backend::Cpu,
            )
            .await
            .map_err(|error| io::Error::other(error.to_string()))?;
            let mut chat = Chat::new(Some(&piper));
            let Start::Started {
                wait_ms,
                input_tail_ms,
            } = execution.start_ready(Some(&engine), &mut chat, Some(96), true)?
            else {
                panic!("request not started")
            };
            diagnostics.request_started(wait_ms, input_tail_ms);
            let deadline = Instant::now() + Duration::from_secs(40);
            while chat.is_active() {
                chat.tick()?;
                let now = Instant::now();
                if let Some((turn, text_us, _)) = chat.streamed_response() {
                    let decision = diagnostics.stream_decision(turn, now);
                    if decision.publish {
                        diagnostics.stream_published(turn, now);
                    }
                    if decision.first {
                        diagnostics.first_workspace_text(text_us)?;
                    }
                }
                if let Some((turn, text_us, audio_us)) = chat.first_response() {
                    diagnostics.first_response(turn, text_us, audio_us, None)?;
                }
                if let Some(load) = diagnostics.sample_load(now, Some(engine.ready().pid)) {
                    diagnostics.event(json!({"event":"load","sample":load}))?;
                }
                assert!(now < deadline, "diagnostic run timed out");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            assert!(chat.take_reply().is_some());
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;
        drop(diagnostics);
        let events = rows(&path);
        let first: Vec<_> = events
            .iter()
            .filter(|row| row["event"] == "first_workspace_text")
            .collect();
        let latency: Vec<_> = events
            .iter()
            .filter(|row| row["event"] == "response_latency")
            .collect();
        let loads: Vec<_> = events.iter().filter(|row| row["event"] == "load").collect();
        assert_eq!(first.len(), 1);
        assert_eq!(latency.len(), 1);
        assert!(!loads.is_empty());
        assert!(latency[0]["first_text_ms"].as_f64().unwrap() > 0.0);
        assert!(latency[0]["first_audio_ms"].as_f64().unwrap() > 0.0);
        assert!(loads[0]["sample"]["fullscreen"].is_boolean());
        assert!(loads[0]["sample"]["cpu"].is_number());
        assert!(events
            .iter()
            .all(|row| row["qpc"].as_i64().is_some() && row["epoch_ms"].as_u64().is_some()));
        crate::voice::emit(
            &json!({"event":"diagnostics_verified","latency":latency[0],"load_samples":loads.len(),"backend":"cpu"}),
        )
    }
}
