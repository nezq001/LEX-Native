use crate::custom_commands::{Entry, Kind};
use serde::Deserialize;
use std::{collections::BTreeMap, env, io, path::PathBuf};

#[derive(Default, Deserialize)]
#[serde(default)]
struct Config {
    apps: BTreeMap<String, Vec<String>>,
    app_aliases: BTreeMap<String, Vec<String>>,
    sites: BTreeMap<String, String>,
    site_aliases: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    phrases: Vec<String>,
    steps: Vec<Step>,
    #[serde(default = "enabled")]
    enabled: bool,
}

fn enabled() -> bool {
    true
}

#[derive(Deserialize)]
struct Step {
    action: String,
    #[serde(default)]
    target: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    seconds: f64,
}

fn line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn load() -> io::Result<(Vec<Entry>, usize)> {
    let root = PathBuf::from(
        env::var_os("LOCALAPPDATA")
            .ok_or_else(|| io::Error::other("Профиль Windows недоступен."))?,
    )
    .join("Lex");
    let config_path = root.join("standalone-config.json");
    let scenario_path = root.join("scenarios.json");
    if !config_path.is_file() && !scenario_path.is_file() {
        return Err(io::Error::other(
            "Настройки и сценарии Python-версии не найдены.",
        ));
    }
    let config: Config = crate::profile::read(&config_path)?;
    let scenarios: Vec<Scenario> = crate::profile::read(&scenario_path)?;
    let mut entries = Vec::new();
    let mut skipped = 0;
    for (name, argv) in &config.apps {
        let [path] = argv.as_slice() else {
            skipped += 1;
            continue;
        };
        if !std::path::Path::new(path).is_absolute() {
            skipped += 1;
            continue;
        }
        let phrases = std::iter::once(name)
            .chain(config.app_aliases.get(name).into_iter().flatten())
            .cloned()
            .collect::<Vec<_>>();
        entries.push(Entry {
            title: name.clone(),
            phrases: phrases.join("; "),
            kind: Kind::Alias,
            content: path.clone(),
        });
    }
    for (name, url) in &config.sites {
        let phrases = std::iter::once(name)
            .chain(config.site_aliases.get(name).into_iter().flatten())
            .map(|alias| format!("открой {alias}"))
            .collect::<Vec<_>>();
        entries.push(Entry {
            title: name.clone(),
            phrases: phrases.join("; "),
            kind: Kind::Command,
            content: format!("сайт {url}"),
        });
    }
    for scenario in scenarios {
        if !scenario.enabled {
            skipped += 1;
            continue;
        }
        let steps = scenario
            .steps
            .iter()
            .map(|step| match step.action.as_str() {
                "open_app" => Some(format!("открой {}", line(&step.target))),
                "close_app" => Some(format!("закрой {}", line(&step.target))),
                "open_site" => config
                    .sites
                    .get(&step.target)
                    .map(|url| format!("сайт {url}")),
                "save_note" => Some(format!("заметка {}", line(&step.text))),
                "speak" => Some(format!("скажи {}", line(&step.text))),
                "wait" => Some(format!("пауза {}", step.seconds)),
                _ => None,
            })
            .collect::<Option<Vec<_>>>();
        if let Some(steps) = steps {
            entries.push(Entry {
                title: scenario.name,
                phrases: scenario.phrases.join("; "),
                kind: Kind::Scenario,
                content: steps.join("\n"),
            });
        } else {
            skipped += 1;
        }
    }
    Ok((entries, skipped))
}
