use std::{
    env,
    error::Error,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use lex_capsule::{Scene, FRAME};

const HELP: &str = "lex-capsule [--monitor N] [--seconds N] [--benchmark N [--frame-timings PATH]] [--dpi 96..240] [--reduced-motion]\nlex-capsule --list-monitors";

#[derive(Default)]
struct Options {
    monitor: Option<usize>,
    dpi: Option<u32>,
    seconds: Option<u64>,
    benchmark: bool,
    frame_timings: Option<PathBuf>,
    reduced_motion: bool,
    list_monitors: bool,
}

impl Options {
    fn parse() -> Result<Option<Self>, Box<dyn Error>> {
        let mut options = Self::default();
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            let value = || format!("{arg} needs a numeric value");
            match arg.as_str() {
                "--help" | "-h" => {
                    println!("{HELP}");
                    return Ok(None);
                }
                "--version" => {
                    println!("lex-capsule {}", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                "--list-monitors" => options.list_monitors = true,
                "--monitor" => options.monitor = Some(args.next().ok_or_else(value)?.parse()?),
                "--dpi" => options.dpi = Some(args.next().ok_or_else(value)?.parse()?),
                "--seconds" | "--benchmark" => {
                    if options.seconds.is_some() {
                        return Err("choose one duration option".into());
                    }
                    options.seconds = Some(args.next().ok_or_else(value)?.parse()?);
                    options.benchmark = arg == "--benchmark";
                }
                "--frame-timings" => {
                    let path = args.next().ok_or("--frame-timings needs a path")?;
                    if path.is_empty() || options.frame_timings.is_some() {
                        return Err(HELP.into());
                    }
                    options.frame_timings = Some(path.into());
                }
                "--reduced-motion" => options.reduced_motion = true,
                _ => return Err(format!("unknown option: {arg}").into()),
            }
        }
        if options.monitor == Some(0)
            || options.dpi.is_some_and(|dpi| !(96..=240).contains(&dpi))
            || options
                .seconds
                .is_some_and(|seconds| !(1..=300).contains(&seconds))
            || (options.benchmark && options.reduced_motion)
            || (options.frame_timings.is_some() && (!options.benchmark || options.list_monitors))
        {
            return Err(HELP.into());
        }
        Ok(Some(options))
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let Some(options) = Options::parse()? else {
        return Ok(());
    };
    if options.list_monitors {
        println!("{}", serde_json::to_string(&lex_capsule::monitors()?)?);
        return Ok(());
    }
    if options.benchmark {
        return lex_capsule::benchmark_with_frame_timings(
            options.monitor.unwrap_or(1),
            options.dpi,
            Duration::from_secs(options.seconds.expect("benchmark has a duration")),
            options.frame_timings.as_deref(),
        );
    }
    let mut scene = Scene::new(
        options.monitor.unwrap_or(1),
        options.dpi,
        options.reduced_motion,
    )?;
    println!("{}", scene.diagnostics("ready"));

    let start = Instant::now();
    let deadline = options
        .seconds
        .map(|seconds| start + Duration::from_secs(seconds));
    let mut next_frame = start;
    while scene.pump()? {
        let now = Instant::now();
        if deadline.is_some_and(|end| now >= end) {
            break;
        }
        scene.animate(now);
        scene.draw()?;
        if scene.active() {
            next_frame += FRAME;
            let now = Instant::now();
            if next_frame <= now {
                let missed = now.duration_since(next_frame).as_nanos() / FRAME.as_nanos() + 1;
                next_frame += FRAME * missed as u32;
            }
            thread::sleep(next_frame.saturating_duration_since(now));
        } else {
            thread::sleep(Duration::from_millis(40));
            next_frame = Instant::now();
        }
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("LEX Native capsule: {error}");
        std::process::exit(1);
    }
}
