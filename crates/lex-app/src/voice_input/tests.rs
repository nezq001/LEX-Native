use super::decoder::{Active, Metadata, Rejection, Task, TaskError};
use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

fn recognizer() -> Recognizer {
    Recognizer::new(
        PathBuf::from("missing-assets"),
        PathBuf::from("missing-runtime"),
    )
}

#[tokio::test]
async fn text_only_service_never_opens_microphone_or_emits_fake_speech() {
    let mut service = Service::text_only("missing-assets".into(), "missing-runtime".into());
    assert!(!service.available());
    assert!(service
        .ensure_microphone(true, Some("missing microphone"), Instant::now())
        .is_none());
    assert!(service.microphone.capture.is_none());
    assert!(matches!(service.read_microphone(Instant::now()), Ok(false)));
    service.set_frame([1000; FRAME]);
    service.reset_utterance();
    service.reset_wake();
    service.prepare_followup(false);
    assert!(service.poll().await.is_none());
    assert!(!service.busy());
}
fn metadata() -> Metadata {
    Metadata {
        engine: "parakeet-int8",
        source: InputSource::RightAlt,
        tail: 23,
        wake_check: false,
        wake_prefix: Vec::new(),
        mode: VoiceMode::Command,
    }
}

#[test]
fn partial_frame_is_recorded_once_then_zero_padded() {
    let mut buffers = Buffers::default();
    buffers.pcm.fill(99);
    buffers.position = 4;
    assert!(buffers.pad_partial());
    assert_eq!(buffers.recorded, vec![99; 4]);
    assert_eq!(buffers.position, 0);
    assert!(buffers.pcm[..4].iter().all(|v| *v == 99));
    assert!(buffers.pcm[4..].iter().all(|v| *v == 0));
    assert!(!buffers.pad_partial());
    assert_eq!(buffers.recorded.len(), 4);
}

#[test]
fn wake_backlog_is_bounded_fifo_and_keeps_capture_time() {
    let mut buffers = Buffers::default();
    let now = Instant::now();
    for i in 0..751 {
        buffers.pcm.fill(i);
        buffers.buffer_wake(now + Duration::from_millis(i as u64));
    }
    assert_eq!(buffers.backlog.len(), 750);
    let backlog = buffers.take_backlog();
    assert_eq!(backlog.front().unwrap().0[0], 0);
    assert_eq!(backlog.back().unwrap().0[0], 749);
    assert_eq!(backlog.back().unwrap().1, now + Duration::from_millis(749));
    assert!(buffers.backlog.is_empty());
}

#[test]
fn clearing_utterance_preserves_device_policy_but_resets_acoustic_markers() {
    let mut buffers = Buffers::default();
    let now = Instant::now();
    buffers.pcm.fill(1000);
    buffers.note_frame(now);
    buffers.record_frame();
    buffers.buffer_wake(now);
    buffers.markers.provisional = true;
    buffers.position = 13;
    buffers.wake_prefix = vec![1000; FRAME];
    let markers = buffers.markers;
    buffers.clear();
    assert!(buffers.recorded.is_empty() && buffers.backlog.is_empty());
    assert_eq!(buffers.position, 0);
    assert!(buffers.wake_prefix.is_empty());
    assert!(buffers.markers.last_voice.is_none() && !buffers.markers.provisional);
    buffers.markers = markers;
    assert_eq!(buffers.markers.last_voice, Some(now));
    assert!(buffers.markers.provisional);
}

#[tokio::test]
async fn short_or_unavailable_request_never_launches_or_queries_hints() {
    let mut recognizer = recognizer();
    for len in [20, 1600] {
        let request = RecognitionRequest {
            engine: lex_audio::asr::Engine::Parakeet,
            pcm: vec![0; len],
            fallback: "текст",
            source: InputSource::RightAlt,
            tail: 0,
            wake_check: false,
            confirmed_wake: false,
            command_offset: None,
            explorer_followup: false,
            mode: VoiceMode::Command,
        };
        assert!(recognizer
            .start(
                request,
                None,
                None,
                |_| panic!("hints evaluated for unavailable decoder"),
                |_| panic!("prompt evaluated for unavailable decoder")
            )
            .unwrap()
            .is_none());
    }
    assert!(!recognizer.busy());
}

#[tokio::test]
async fn recognition_result_is_delivered_once_with_original_metadata() {
    let mut recognizer = recognizer();
    recognizer.active = Some(Active {
        task: Task::new(tokio::spawn(async {
            Ok(("Список окон".into(), true))
        })),
        metadata: metadata(),
    });
    tokio::task::yield_now().await;
    let done = recognizer.poll().await.unwrap();
    assert_eq!(done.metadata.engine, "parakeet-int8");
    assert_eq!(done.metadata.source, InputSource::RightAlt);
    assert_eq!(done.metadata.tail, 23);
    assert!(!done.metadata.wake_check);
    assert!(done.metadata.mode == VoiceMode::Command);
    assert_eq!(done.result.unwrap(), ("Список окон".into(), true));
    assert!(done.rejection.is_none());
    assert!(!recognizer.busy());
    assert!(recognizer.poll().await.is_none());
}

#[tokio::test]
async fn decoder_error_is_failure_data_with_engine_and_source() {
    let mut recognizer = recognizer();
    recognizer.active = Some(Active {
        task: Task::new(tokio::spawn(async {
            Err(TaskError::Failed("ошибка декодера".into()))
        })),
        metadata: metadata(),
    });
    tokio::task::yield_now().await;
    let done = recognizer.poll().await.unwrap();
    assert_eq!(done.result.unwrap_err(), "ошибка декодера");
    assert_eq!(done.metadata.engine, "parakeet-int8");
    assert!(done.rejection.is_none());
}

#[tokio::test]
async fn rejected_followup_preserves_empty_result_and_reports_reason_once() {
    for (reason, label) in [
        (Rejection::MissingWakeContext, "missing_wake_context"),
        (Rejection::MissingWakeWord, "missing_wake_word"),
        (Rejection::EmptyCommand, "empty_command"),
        (Rejection::UncorroboratedCommand, "uncorroborated_command"),
    ] {
        let mut recognizer = recognizer();
        recognizer.active = Some(Active {
            task: Task::new(tokio::spawn(
                async move { Err(TaskError::Rejected(reason)) },
            )),
            metadata: metadata(),
        });
        while !recognizer.active.as_ref().unwrap().task.0.is_finished() {
            tokio::task::yield_now().await;
        }
        let done = recognizer.poll().await.unwrap();
        assert_eq!(done.result.unwrap(), (String::new(), false));
        assert_eq!(done.rejection, Some(reason));
        assert_eq!(done.rejection.unwrap().label(), label);
        assert!(!recognizer.busy());
        assert!(recognizer.poll().await.is_none());
    }
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn cancelling_or_dropping_recognition_aborts_owned_work() {
    for cancel in [true, false] {
        let mut recognizer = recognizer();
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = Dropped(dropped.clone());
        recognizer.active = Some(Active {
            task: Task::new(tokio::spawn(async move {
                let _guard = guard;
                std::future::pending::<Result<(String, bool), TaskError>>().await
            })),
            metadata: metadata(),
        });
        tokio::task::yield_now().await;
        assert!(recognizer.poll().await.is_none());
        if cancel {
            recognizer.cancel();
            assert!(!recognizer.busy());
            assert!(recognizer.poll().await.is_none());
        } else {
            drop(recognizer);
        }
        tokio::task::yield_now().await;
        assert!(dropped.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn failed_worker_join_clears_busy_state() {
    let mut recognizer = recognizer();
    let task = tokio::spawn(std::future::pending::<Result<(String, bool), TaskError>>());
    task.abort();
    recognizer.active = Some(Active {
        task: Task::new(task),
        metadata: metadata(),
    });
    tokio::task::yield_now().await;
    let done = recognizer
        .poll()
        .await
        .expect("cancelled task must become completion data");
    assert!(done.result.unwrap_err().contains("cancel"));
    assert_eq!(done.metadata.source, InputSource::RightAlt);
    assert!(!recognizer.busy());
    assert!(recognizer.poll().await.is_none());
}

#[test]
fn microphone_retry_and_error_deduplication_survive_utterance_reset() {
    let mut mic = Microphone::new();
    let now = Instant::now();
    let first = mic.failure("нет устройства".into(), true, now);
    assert!(first.report && first.opening);
    assert!(!mic.can_open(now + Duration::from_secs(1)));
    assert!(mic.can_open(now + Duration::from_secs(2)));
    let repeated = mic.failure("нет устройства".into(), true, now);
    assert!(!repeated.report);
    mic.reset_device(now);
    assert!(mic.can_open(now));
    let read = mic.failure("поток потерян".into(), false, now);
    assert!(read.report && !read.opening);
}

#[tokio::test]
async fn active_recognition_cannot_be_replaced_by_a_second_request() {
    let mut recognizer = recognizer();
    recognizer.active = Some(Active {
        task: Task::new(tokio::spawn(std::future::pending::<
            Result<(String, bool), TaskError>,
        >())),
        metadata: metadata(),
    });
    let request = RecognitionRequest {
        engine: lex_audio::asr::Engine::Whisper,
        pcm: vec![0; 1600],
        fallback: "новый",
        source: InputSource::Wake,
        tail: 0,
        wake_check: true,
        confirmed_wake: false,
        command_offset: None,
        explorer_followup: false,
        mode: VoiceMode::Command,
    };
    assert_eq!(
        recognizer
            .start(request, None, None, |_| false, |_| String::new())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(recognizer.busy());
    assert_eq!(
        recognizer.active.as_ref().unwrap().metadata.engine,
        "parakeet-int8"
    );
    recognizer.cancel();
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires explicitly supplied Vosk, Whisper, Parakeet and Windows microphone; no recorded audio is persisted"]
async fn responsibility_windows_voice_input_native_devices_and_asr() {
    use crate::wake::{Wake, WakeEvent};
    use lex_audio::{
        speech::{wave_frames, Event, Speech},
        Vosk,
    };
    let assets = PathBuf::from(
        std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("Supply isolated test assets"),
    );
    let fixtures = PathBuf::from(
        std::env::var_os("LEX_VOICE_TEST_FIXTURES").expect("Supply existing speech fixtures"),
    );
    let runtime = assets.join("runtime");
    let vosk = Vosk::open(
        &runtime.join("vosk/libvosk.dll"),
        &assets.join("models/vosk"),
    )
    .unwrap();
    let mut wake = Wake::new(&vosk).unwrap();
    let mut speech = Speech::new(&vosk).unwrap();
    let mut service = Service::text_only(assets.clone(), runtime.clone());
    service.ready = true;
    let now = Instant::now();
    let error = service
        .ensure_microphone(true, Some("LEX_QA_NONEXISTENT_INPUT_DEVICE"), now)
        .unwrap();
    assert!(error.report && error.opening);
    service.reset_utterance();
    assert!(service
        .ensure_microphone(true, None, now + Duration::from_secs(1))
        .is_none());
    assert!(service.microphone.capture.is_none());
    service.reset_device(Instant::now());
    let result = service.ensure_microphone(true, None, Instant::now());
    assert!(
        result.is_none(),
        "Could not open Windows default microphone"
    );
    let name = service.microphone_changed().unwrap().unwrap();
    assert!(!name.is_empty());
    let start = Instant::now();
    let mut frames = 0;
    while frames < 3 {
        if service.read_microphone(Instant::now()).ok() == Some(true) {
            frames += 1;
        }
        assert!(start.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    service.close_microphone();
    assert_eq!(service.microphone_changed(), Some(None));
    println!("VOICE_MIC name={name} frames={frames} missing_device_recovered=true");
    for file in ["silence.wav", "quiet-noise.wav"] {
        wake.reset();
        speech.reset();
        for frame in wave_frames(&fixtures.join(file)).unwrap() {
            service.set_frame(frame);
            assert!(
                !matches!(
                    wake.feed(&frame, &mut speech).unwrap(),
                    Some(WakeEvent::Matched { .. })
                ),
                "false wake on {file}"
            );
        }
    }
    service.reset_utterance();
    speech.reset();
    let mut partials = 0;
    let mut text = String::new();
    for frame in wave_frames(&fixtures.join("ru-2.wav")).unwrap() {
        service.set_frame(frame);
        service.note_frame(Instant::now());
        service.record_frame();
        for event in speech.feed(&frame).unwrap() {
            match event {
                Event::Partial { text, .. } if !text.is_empty() => partials += 1,
                Event::Final { text: part, .. } => crate::wake::append(&mut text, &part),
                _ => {}
            }
        }
    }
    crate::wake::append(&mut text, &speech.finish_now().unwrap());
    assert!(partials > 0);
    assert!(text.contains("сегодня"), "{text}");
    println!("VOICE_VOSK partials={partials} text={text}");
    let worker = Worker::start(&runtime, &assets).unwrap();
    let warm = Instant::now();
    loop {
        if let Some(status) = worker.status() {
            println!("VOICE_PARAKEET_WARM ms={}", status.unwrap());
            break;
        }
        assert!(warm.elapsed() < Duration::from_secs(30));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (engine, file, source, fallback) in [
        (
            lex_audio::asr::Engine::Parakeet,
            "ru-0.wav",
            InputSource::RightAlt,
            "какая громкость",
        ),
        (
            lex_audio::asr::Engine::Whisper,
            "ru-0.wav",
            InputSource::Wake,
            "какая громкость",
        ),
        (
            lex_audio::asr::Engine::Whisper,
            "ru-2.wav",
            InputSource::Test,
            "сегодня утром",
        ),
    ] {
        service.reset_utterance();
        let frames = wave_frames(&fixtures.join(file)).unwrap();
        let pcm: Vec<i16> = frames.into_iter().flatten().collect();
        let reference = if matches!(engine, lex_audio::asr::Engine::Parakeet) {
            let worker = worker.clone();
            let samples = pcm.clone();
            Some(
                tokio::task::spawn_blocking(move || worker.recognize(samples))
                    .await
                    .unwrap()
                    .unwrap(),
            )
        } else if source == InputSource::Test {
            let samples = pcm.clone();
            let assets = assets.clone();
            let runtime = runtime.clone();
            Some(
                tokio::task::spawn_blocking(move || {
                    engine
                        .recognize(&assets, &runtime, &samples)
                        .map_err(|error| error.to_string())
                })
                .await
                .unwrap()
                .unwrap(),
            )
        } else {
            None
        };
        let started = Instant::now();
        let request = RecognitionRequest {
            engine,
            pcm,
            fallback,
            source,
            tail: 0,
            wake_check: false,
            confirmed_wake: false,
            command_offset: None,
            explorer_followup: false,
            mode: VoiceMode::Command,
        };
        let info = service
            .start(request, Some(worker.clone()), |_| false, |_| String::new())
            .unwrap()
            .expect("required decoder unavailable");
        let done = loop {
            if let Some(done) = service.poll().await {
                break done;
            }
            assert!(started.elapsed() < Duration::from_secs(45));
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let (text, fast) = done.result.unwrap();
        let normalized = crate::custom_commands::key(&text);
        if let Some(reference) = reference {
            assert_eq!(text, reference, "extraction changed native decoder output");
            println!(
                "VOICE_DECODER_REFERENCE engine={} equal=true ground_truth_exact={}",
                engine.name(),
                normalized
                    == if file == "ru-0.wav" {
                        "какая громкость"
                    } else {
                        "сегодня утром я проверил расписание поездов"
                    }
            );
        } else if file == "ru-0.wav" {
            assert_eq!(normalized, "какая громкость");
        } else {
            assert!(
                normalized.contains("сегодня") && normalized.contains("утром"),
                "{text}"
            );
        }
        assert_eq!(done.metadata.source, source);
        assert!(!service.busy());
        println!(
            "VOICE_ASR engine={} warmed={} source={} fast={fast} elapsed_ms={} text={text}",
            info.engine,
            info.warmed,
            source.label(),
            started.elapsed().as_millis()
        );
    }
}

#[tokio::test]
async fn runtime_decoder_error_discards_input_and_cancels_pending_recognition() {
    let mut service = Service::text_only("assets".into(), "runtime".into());
    service.buffers.pcm.fill(1200);
    service.buffers.position = 15;
    service.buffers.record_frame();
    service.buffers.buffer_wake(Instant::now());
    service.recognizer.active = Some(Active {
        task: Task::new(tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(("stale command".into(), false))
        })),
        metadata: metadata(),
    });
    let result: AudioResult<()> =
        service.decoder_result(Err(std::io::Error::other("Vosk rejected audio").into()));
    assert_eq!(result.unwrap_err().to_string(), "Vosk rejected audio");
    assert!(!service.available() && !service.busy());
    assert!(service.microphone.capture.is_none());
    assert!(!service.has_recording() && service.take_backlog().is_empty());
    assert_eq!(service.buffers.position, 0);
    assert_eq!(service.frame(), &[0; FRAME]);
    assert_eq!(service.take_error().as_deref(), Some("Vosk rejected audio"));
    assert!(service.take_error().is_none());
    assert!(service.poll().await.is_none());
}

#[test]
fn successful_decoder_result_preserves_buffered_audio() {
    let mut service = Service::text_only("assets".into(), "runtime".into());
    service.set_frame([700; FRAME]);
    service.record_frame();
    assert_eq!(
        service
            .decoder_result(Ok::<_, Box<dyn std::error::Error>>(42))
            .unwrap(),
        42
    );
    assert!(service.has_recording());
    assert!(service.take_error().is_none());
}

#[tokio::test]
async fn panicked_recognition_is_failure_data_and_next_request_can_complete() {
    let mut recognizer = recognizer();
    recognizer.active = Some(Active {
        task: Task::new(tokio::spawn(async {
            panic!("QA decoder task panic");
        })),
        metadata: metadata(),
    });
    while !recognizer.active.as_ref().unwrap().task.0.is_finished() {
        tokio::task::yield_now().await;
    }
    let done = recognizer
        .poll()
        .await
        .expect("task panic must become completion data");
    assert!(done.result.unwrap_err().contains("panic"));
    assert_eq!(done.metadata.source, InputSource::RightAlt);
    assert!(!recognizer.busy());
    recognizer.active = Some(Active {
        task: Task::new(tokio::spawn(async {
            Ok(("fresh transcript".into(), false))
        })),
        metadata: metadata(),
    });
    while !recognizer.active.as_ref().unwrap().task.0.is_finished() {
        tokio::task::yield_now().await;
    }
    let next = recognizer.poll().await.unwrap();
    assert_eq!(next.result.unwrap().0, "fresh transcript");
    assert!(recognizer.poll().await.is_none());
}

#[tokio::test]
async fn dropping_asr_task_signals_native_cancellation() {
    let cancelled = Arc::new(AtomicBool::new(false));
    let task = Task::with_cancel(tokio::spawn(std::future::pending()), cancelled.clone());
    drop(task);
    assert!(cancelled.load(Ordering::SeqCst));
}

#[test]
fn reset_discards_a_late_speech_reply_and_keeps_the_warm_worker() {
    let mut service = Service::text_only("assets".into(), "runtime".into());
    let (worker, replies, requests, cancelled) = acoustic::test_worker();
    service.worker = Some(worker);
    service.ready = true;
    service
        .request(Operation::Frame([0; FRAME], false))
        .unwrap();
    let (id, _) = requests.try_recv().unwrap();
    service.reset_utterance();
    replies
        .send(Ok((id, Output::Speech(Vec::new(), 20))))
        .unwrap();
    assert!(service.acoustic_result().unwrap().is_none());
    assert!(matches!(
        requests.try_recv(),
        Ok((
            0,
            Operation::Reset {
                wake: true,
                speech: true
            }
        ))
    ));
    replies.send(Ok((0, Output::Reset))).unwrap();
    assert!(service.acoustic_result().unwrap().is_none());
    assert!(service.available() && !service.running());
    assert!(!cancelled.load(Ordering::Acquire));
}

#[test]
fn expired_cancellation_retires_the_acoustic_session() {
    let mut service = Service::text_only("assets".into(), "runtime".into());
    let (worker, _replies, _requests, cancelled) = acoustic::test_worker();
    service.worker = Some(worker);
    service.ready = true;
    service
        .request(Operation::Frame([0; FRAME], false))
        .unwrap();
    service.reset_utterance();
    service.cancel_acoustic();
    service.cancel_by = Some(Instant::now());
    assert!(service.acoustic_result().unwrap().is_none());
    assert!(cancelled.load(Ordering::Acquire));
    assert!(!service.available() && !service.running());
}

#[test]
#[ignore = "requires an isolated installed helper and local Russian speech fixture"]
fn windows_acoustic_worker_preserves_dictation_partials_and_final() {
    use lex_audio::{
        speech::{wave_frames, Event, Speech},
        Vosk,
    };

    let assets = PathBuf::from(std::env::var_os("LEX_MODEL_TEST_ASSETS").expect("isolated assets"));
    let fixtures =
        PathBuf::from(std::env::var_os("LEX_VOICE_TEST_FIXTURES").expect("speech fixtures"));
    let dll = assets.join("runtime/vosk/libvosk.dll");
    let model = assets.join("models/vosk");
    let frames = wave_frames(&fixtures.join("ru-2.wav")).unwrap();
    let native = Vosk::open(&dll, &model).unwrap();
    let mut baseline = Speech::new(&native).unwrap();
    let worker = acoustic::Worker::start(dll, model, Arc::default()).unwrap();
    let poll = || {
        let deadline = Instant::now() + Duration::from_secs(16);
        loop {
            if let Some(result) = worker.poll() {
                return result.unwrap();
            }
            assert!(Instant::now() < deadline, "worker did not reply");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    assert!(matches!(poll(), (0, Output::Ready)));
    let mut partials = 0;
    let mut finals = 0;
    let transcript = |events: Vec<Event>| {
        events
            .into_iter()
            .filter_map(|event| match event {
                Event::Partial { text, .. } => Some((false, text)),
                Event::Final { text, .. } => Some((true, text)),
                Event::SpeechStart { .. } => None,
            })
            .collect::<Vec<_>>()
    };
    for (index, frame) in frames.into_iter().enumerate() {
        let id = index as u64 + 1;
        worker.send(id, Operation::Frame(frame, false)).unwrap();
        let expected = transcript(baseline.feed(&frame).unwrap());
        let (returned, Output::Speech(events, audio_ms)) = poll() else {
            panic!("speech reply expected")
        };
        assert_eq!(returned, id);
        assert_eq!(audio_ms, baseline.audio_ms());
        let got = transcript(events);
        assert_eq!(expected, got);
        partials += got
            .iter()
            .filter(|(done, text)| !done && !text.is_empty())
            .count();
        finals += got
            .iter()
            .filter(|(done, text)| *done && !text.is_empty())
            .count();
    }
    worker.send(u64::MAX, Operation::Finish(None)).unwrap();
    let (id, Output::Finished(text)) = poll() else {
        panic!("finish reply expected")
    };
    assert_eq!(id, u64::MAX);
    assert_eq!(text, baseline.finish_now().unwrap());
    assert!(partials > 0 && (finals > 0 || !text.is_empty()));
    println!(
        "dictation worker parity: partials={partials}, finals={finals}, trailing_final={}",
        !text.is_empty()
    );
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires isolated Windows speech models and two explicit cursor recordings"]
async fn windows_cursor_uses_bounded_russian_retry() {
    use crate::wake::{self, WakeEvent};
    use lex_audio::{asr::Engine, Vosk};

    let assets = PathBuf::from(std::env::var_os("LEX_MODEL_TEST_ASSETS").unwrap());
    let fixtures = PathBuf::from(std::env::var_os("LEX_VOICE_TEST_FIXTURES").unwrap());
    let runtime = assets.join("runtime");
    let vosk = Vosk::open(
        &runtime.join("vosk/libvosk.dll"),
        &assets.join("models/vosk"),
    )
    .unwrap();
    let mut recognizer = Recognizer::new(assets, runtime);
    for (file, preview, expected) in [
        (
            "right-100.wav",
            "перемести курсор вправо",
            "курсор вправо 100",
        ),
        ("left-100.wav", "перемести курсор влево", "курсор влево 100"),
    ] {
        let (pcm, offset) = wake::replay(&vosk, &fixtures.join(file))
            .unwrap()
            .into_iter()
            .find_map(|event| match event {
                WakeEvent::Matched {
                    pcm,
                    command_offset: Some(offset),
                    preview_only: false,
                    ..
                } => Some((pcm, offset)),
                _ => None,
            })
            .expect("fixture must contain a confirmed same-utterance wake");
        let request = RecognitionRequest {
            engine: Engine::Whisper,
            pcm,
            fallback: preview,
            source: InputSource::Wake,
            tail: 0,
            wake_check: true,
            confirmed_wake: true,
            command_offset: Some(offset),
            explorer_followup: false,
            mode: VoiceMode::Command,
        };
        let start = Instant::now();
        recognizer
            .start(request, None, None, |_| false, |_| String::new())
            .unwrap()
            .expect("Whisper is required for this check");
        let done = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                if let Some(done) = recognizer.poll().await {
                    break done;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let (text, fast) = done.result.unwrap();
        assert!(fast, "{file}: bounded retry did not confirm the command");
        assert!(
            strip_wake_word(&text).is_some_and(|command| crate::cursor::agrees(command, expected)),
            "{file}: {text}"
        );
        println!(
            "CURSOR_BOUNDED_RUSSIAN fixture={file} elapsed_ms={}",
            start.elapsed().as_millis()
        );
    }
}
