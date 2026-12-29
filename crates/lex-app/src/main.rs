#![forbid(unsafe_code)]

use lex_app::session;
use lex_app::{dialogue, voice};

use lex_core::{
    config::{Config, LegacyProfile},
    tasks::{TaskOutcome, TaskSupervisor},
};
use std::{error::Error, io, path::Path, process::ExitCode, time::Duration};
use tracing::{info, Level};

const HELP: &str = "LEX Native Foundation
  lex-native list-tools
  lex-native windows-list
  lex-native session <catalog.json> <journal-directory>
  lex-native history <journal-directory>
  lex-native audio-listen <vosk.dll> <model-dir> <seconds>
  lex-native audio-wake-replay <vosk.dll> <model-dir> <pcm16.wav>
  lex-native audio-replay <vosk.dll> <model-dir> <pcm16.wav>
  lex-native audio-speak <piper.exe> <voice.onnx> <text>
  lex-native audio-demo <vosk.dll> <model-dir> <piper.exe> <voice.onnx> <seconds> [--headphones]
  lex-native audio-barge-replay <vosk.dll> <model-dir> <piper.exe> <voice.onnx> <pcm16.wav>
  lex-native llm-ask <cpu|cuda> <llama-server.exe> <qwen.gguf> <prompt>
  lex-native llm-speak <cpu|cuda> <llama-server.exe> <qwen.gguf> <piper.exe> <voice.onnx> <prompt...>
  lex-native audio-chat <cpu|cuda> <llama-server.exe> <qwen.gguf> <vosk.dll> <model-dir> <piper.exe> <voice.onnx> <seconds> [--headphones] [--reduced-motion] [--no-capsule]
  lex-native audio-chat-replay <cpu|cuda> <llama-server.exe> <qwen.gguf> <vosk.dll> <model-dir> <piper.exe> <voice.onnx> <interruption.wav> [initial.wav] [--reduced-motion] [--no-capsule]
  lex-native screen <assets> <runtime> <auto|cpu|cuda> <request>
  lex-native agent-sessions [profile-directory]
  lex-native agent-mcp [profile-directory [claude-desktop]]
  lex-native agent-hook [profile-directory] <agent> <event>
  lex-native web-key <profile-directory>  (key from stdin)
  lex-native web-search <profile-directory> <query>
  lex-native web-answer <profile-directory> <assets> <cpu|cuda> <query>
  lex-native local <profile-directory> <text>
  lex-native import-python-settings <config.json> <profile-directory>
  lex-native check [config.json]
  lex-native inspect-legacy <standalone-config.json>";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_max_level(Level::INFO)
        .with_writer(io::stderr)
        .with_ansi(false)
        .init();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("LEX Native: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => println!("{HELP}"),
        [flag] if flag == "--help" || flag == "-h" => println!("{HELP}"),
        [flag] if flag == "--version" => println!("lex-native {}", lex_app::VERSION),
        [command, dll, model, parent] if command == "vosk-worker" => {
            let parent = parent
                .to_str()
                .ok_or_else(|| io::Error::other("parent PID"))?
                .parse::<u32>()?;
            lex_audio::run_vosk_worker(Path::new(dll), Path::new(model), parent)?;
        }
        [command, runtime, assets, parent] if command == "parakeet-worker" => {
            let parent = parent
                .to_str()
                .ok_or_else(|| io::Error::other("parent PID"))?
                .parse::<u32>()?;
            lex_audio::parakeet::run_worker(Path::new(runtime), Path::new(assets), parent)?;
        }
        [command, engine, assets, runtime, wave] if command == "transcribe" => {
            let engine = match engine.to_str() {
                Some("whisper") => lex_audio::asr::Engine::Whisper,
                Some("parakeet") => lex_audio::asr::Engine::Parakeet,
                _ => return Err(io::Error::other("whisper | parakeet").into()),
            };
            let audio: Vec<_> = lex_audio::speech::wave_frames(Path::new(wave))?
                .into_iter()
                .flatten()
                .collect();
            let start = std::time::Instant::now();
            let text = engine.recognize(Path::new(assets), Path::new(runtime), &audio)?;
            println!(
                "{}",
                serde_json::json!({"engine":engine.name(),"text":text,"ms":start.elapsed().as_millis()})
            );
        }
        [command, manifest, setup] if command == "verify-update" => {
            lex_app::updates::verify_package(Path::new(manifest), Path::new(setup))?;
            println!("Update verified");
        }
        [command, rest @ ..] if command.to_str().is_some_and(dialogue::handles) => {
            dialogue::run(command, rest).await?;
        }
        [command, rest @ ..]
            if command
                .to_str()
                .is_some_and(|cmd| cmd.starts_with("audio-")) =>
        {
            voice::run(command, rest)?;
        }
        [command] if command == "list-tools" => {
            println!("{}", serde_json::to_string(lex_core::commands::REGISTRY)?);
        }
        [command, directory] if command == "history" => {
            let receipts = lex_core::journal::Journal::history(Path::new(directory))?;
            println!("{}", serde_json::to_string(&receipts)?);
        }
        [command, catalog, directory] if command == "session" => {
            session::run(Path::new(catalog), Path::new(directory))?;
        }
        [command] if command == "windows-list" => {
            println!("{}", serde_json::to_string(&lex_windows::windows()?)?);
        }
        [command, assets, runtime, backend, prompt] if command == "screen" => {
            use lex_app::perception::{self, Request, Resources, Target};
            let backend = backend
                .to_str()
                .filter(|value| *value != "auto")
                .map(str::parse)
                .transpose()?;
            let request = prompt
                .to_str()
                .and_then(Request::parse)
                .ok_or_else(|| io::Error::other("expected an explicit screen or gaming request"))?;
            let target =
                Target::foreground().ok_or_else(|| io::Error::other("no foreground window"))?;
            let answer = perception::run(
                Resources {
                    assets: assets.into(),
                    runtime: runtime.into(),
                    backend,
                },
                target,
                request,
            )
            .await
            .map_err(io::Error::other)?;
            println!("{}", serde_json::to_string(&answer)?);
        }
        [command, rest @ ..] if command == "agent-sessions" || command == "agent-mcp" => {
            let root = match rest {
                [] => lex_app::profile::default_root()?,
                [root] => root.into(),
                [root, client] if command == "agent-mcp" && client == "claude-desktop" => {
                    root.into()
                }
                _ => return Err(io::Error::other(HELP).into()),
            };
            if command == "agent-mcp" {
                lex_app::hub::mcp(&root, rest.len() == 2).await?;
            } else {
                println!("{}", lex_app::hub::sessions(&root).await?);
            }
        }
        [command, rest @ ..] if command == "agent-hook" => {
            let (root, agent, event) = match rest {
                [agent, event] => (lex_app::profile::default_root()?, agent, event),
                [root, agent, event] => (root.into(), agent, event),
                _ => return Err(io::Error::other(HELP).into()),
            };
            lex_app::hub::hook(&root, &agent.to_string_lossy(), &event.to_string_lossy()).await;
            if agent == "gemini" || agent == "cursor" || agent == "antigravity" {
                println!("{{}}");
            }
        }
        [command, root] if command == "web-key" => {
            lex_app::web_search::configure_key(Path::new(root))?
        }
        [command, root, query] if command == "web-search" => {
            let search = lex_app::web_search::search(Path::new(root), &query.to_string_lossy())?;
            println!("{}", serde_json::to_string(&search)?);
        }
        [command, root, assets, backend, query] if command == "web-answer" => {
            use lex_app::web_search;
            let question: String = query.to_string_lossy().chars().take(350).collect();
            let search = web_search::search(Path::new(root), &question)?;
            let backend: lex_llm::Backend = backend.to_string_lossy().parse()?;
            let assets = Path::new(assets);
            let server = assets.join(if backend == lex_llm::Backend::Cuda {
                "runtime/llama-cuda/llama-server.exe"
            } else {
                "runtime/llama/llama-server.exe"
            });
            let model = assets.join("models/llm/Qwen3.5-4B-Q4_K_M.gguf");
            let engine = lex_llm::Engine::start(&server, &model, backend)
                .await
                .map_err(io::Error::other)?;
            let generation = engine
                .grounded_answer(&question, &web_search::snippets(&search.sources))
                .map_err(io::Error::other)?;
            let answer = web_search::complete(generation, search.sources).await;
            println!("{}", serde_json::to_string(&answer)?);
        }
        [command, root] if command == "scan-apps" => {
            lex_app::actions::scan_applications(Path::new(root))?;
        }
        [command, root, text] if command == "local" => {
            let mut actions = lex_app::actions::Actions::open(Path::new(root))?;
            let answer = actions.run(
                text.to_str()
                    .ok_or_else(|| io::Error::other("expected Unicode text"))?,
                lex_app::actions::Target::capture(),
            );
            println!("{}", serde_json::json!({"answer":answer}));
        }
        [command, source, root] if command == "import-python-settings" => {
            let settings = lex_app::profile::import_python(Path::new(source), Path::new(root))?;
            println!("{}", serde_json::to_string(&settings)?);
        }
        [command] if command == "check" => check(Config::default()).await?,
        [command, path] if command == "check" => check(Config::load(Path::new(path))?).await?,
        [command, path] if command == "inspect-legacy" => {
            let legacy = LegacyProfile::inspect(Path::new(path))?;
            println!(
                "legacy_config=readable app_version_present={} wake_word_present={} ptt_hotkey_present={} model_present={}",
                legacy.app_version.is_some(), legacy.wake_word.is_some(),
                legacy.ptt_hotkey.is_some(), legacy.llm_model.is_some(),
            );
        }
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, HELP).into()),
    }
    Ok(())
}

async fn check(config: Config) -> Result<(), Box<dyn Error>> {
    info!(schema = config.schema_version, mode = ?config.performance_mode, "configuration validated");
    let mut tasks = TaskSupervisor::default();
    let (ready, started) = tokio::sync::oneshot::channel();
    tasks.spawn("cancellation-check", |token| async move {
        if ready.send(()).is_err() {
            return TaskOutcome::Failed;
        }
        token.cancelled().await;
        TaskOutcome::Cancelled
    })?;
    tokio::time::timeout(Duration::from_secs(1), started).await??;
    let report = tasks.shutdown(Duration::from_secs(1)).await;
    if report.cancelled != 1 || report.aborted != 0 || report.failed != 0 {
        return Err(io::Error::other("task did not stop cooperatively").into());
    }
    info!(cancelled = report.cancelled, "task shutdown verified");
    println!("foundation=ok");
    Ok(())
}
