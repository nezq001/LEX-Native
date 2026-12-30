use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Default, Deserialize, Serialize)]
pub(crate) struct Library {
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Entry {
    pub title: String,
    pub phrases: String,
    pub kind: Kind,
    pub content: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Kind {
    Command,
    Alias,
    Scenario,
}

#[derive(Clone)]
pub(crate) enum Step {
    Deadlock(crate::steam::Action),
    Open(String),
    Close(String),
    Site(String),
    Note(String),
    Task(String),
    Speak(String),
    Wait(Duration),
    System(crate::system_intents::Action),
}

pub(crate) fn key(text: &str) -> String {
    text.to_lowercase()
        .replace('ё', "е")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

impl Entry {
    pub fn phrases(&self) -> impl Iterator<Item = String> + '_ {
        self.phrases
            .split(';')
            .map(key)
            .filter(|value| !value.is_empty())
    }

    pub fn target(&self) -> io::Result<String> {
        let target = self.content.trim();
        if Path::new(target).is_absolute() {
            let path = PathBuf::from(target);
            lex_core::commands::validate_executable(&path).map_err(io::Error::other)?;
            Ok(alias_id(&path))
        } else if valid_id(target) {
            Ok(target.into())
        } else {
            Err(io::Error::other(
                "Укажите ID приложения или полный путь к EXE.",
            ))
        }
    }

    pub fn steps(&self) -> io::Result<Vec<Step>> {
        if self.kind == Kind::Alias {
            return Ok(vec![Step::Open(self.target()?)]);
        }
        let lines = self
            .content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        if lines.is_empty() || lines.len() > 16 || (self.kind == Kind::Command && lines.len() != 1)
        {
            return Err(io::Error::other(
                "Укажите один шаг для команды или до 16 шагов для сценария.",
            ));
        }
        let steps = lines
            .into_iter()
            .map(parse_step)
            .collect::<io::Result<Vec<_>>>()?;
        let pause: Duration = steps
            .iter()
            .filter_map(|step| match step {
                Step::Wait(duration) => Some(*duration),
                _ => None,
            })
            .sum();
        if pause > Duration::from_secs(120) {
            return Err(io::Error::other(
                "Суммарная пауза не может превышать 120 секунд.",
            ));
        }
        Ok(steps)
    }
}

fn parse_step(line: &str) -> io::Result<Step> {
    if let Some(action) = crate::system_intents::parse(line) {
        return action.map(Step::System);
    }
    let (action, data) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
    let data = data.trim();
    let text = || -> io::Result<String> {
        if data.is_empty() || data.len() > 3000 {
            return Err(io::Error::other("Укажите текст длиной до 3000 байт."));
        }
        Ok(data.into())
    };
    let step = match key(action).as_str() {
        "открой" | "закрой" if !key(data).is_empty() => {
            if key(action) == "открой" { Step::Open(data.into()) } else { Step::Close(data.into()) }
        }
        "сайт" => Step::Site(site(data)?),
        "заметка" => Step::Note(text()?),
        "задача" => Step::Task(text()?),
        "скажи" => Step::Speak(text()?),
        "пауза" => {
            let seconds = data.replace(',', ".").parse::<f64>().ok()
                .filter(|seconds| (0.0..=30.0).contains(seconds))
                .ok_or_else(|| io::Error::other("Пауза должна быть от 0 до 30 секунд."))?;
            Step::Wait(Duration::from_secs_f64(seconds))
        }
        _ => return Err(io::Error::other("Шаг должен начинаться со слова «открой», «закрой», «сайт», «заметка», «задача», «скажи» или «пауза».")),
    };
    Ok(step)
}

pub(crate) fn site(text: &str) -> io::Result<String> {
    url::Url::parse(text)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
        .map(|url| url.into())
        .ok_or_else(|| io::Error::other("Укажите полный адрес сайта http:// или https://."))
}

pub(crate) fn valid_id(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

pub(crate) fn alias_id(path: &Path) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    format!("custom-{:016x}", hash.finish())
}

impl Library {
    pub fn validate(&self) -> io::Result<()> {
        if self.entries.len() > 200 {
            return Err(io::Error::other("Можно сохранить до 200 записей."));
        }
        let mut used = HashSet::new();
        for entry in &self.entries {
            let phrases: Vec<_> = entry.phrases().collect();
            if entry.title.trim().is_empty()
                || entry.title.chars().count() > 100
                || !(1..=20).contains(&phrases.len())
                || phrases.iter().any(|phrase| phrase.chars().count() > 200)
            {
                return Err(io::Error::other(
                    "Укажите название и от 1 до 20 фраз через точку с запятой.",
                ));
            }
            if !phrases
                .into_iter()
                .all(|phrase| used.insert((entry.kind == Kind::Alias, phrase)))
            {
                return Err(io::Error::other("Одна и та же фраза уже используется."));
            }
            // A disconnected executable must not block unrelated edits.
            if entry.kind != Kind::Alias {
                entry.steps()?;
            }
        }
        Ok(())
    }

    pub fn alias(&self, name: &str) -> Option<&Entry> {
        let name = key(name);
        self.entries
            .iter()
            .find(|entry| entry.kind == Kind::Alias && entry.phrases().any(|phrase| phrase == name))
    }

    // The decoder only needs trigger phrases, never the actions or their contents.
    pub fn command_matcher(&self, include_aliases: bool) -> impl Fn(&str) -> bool + Send + 'static {
        let phrases: HashSet<_> = self
            .entries
            .iter()
            .filter(|entry| include_aliases || entry.kind != Kind::Alias)
            .flat_map(Entry::phrases)
            .collect();
        move |text| !phrases.is_empty() && phrases.contains(&key(text))
    }

    pub fn command(&self, text: &str) -> Option<&Entry> {
        let text = key(text);
        self.entries
            .iter()
            .find(|entry| entry.kind != Kind::Alias && entry.phrases().any(|phrase| phrase == text))
    }
}

#[test]
fn decoder_matches_commands_and_scenarios_but_not_aliases() {
    let library = Library {
        entries: [
            (Kind::Command, "Про лёд; ещё"),
            (Kind::Alias, "игра"),
            (Kind::Scenario, "Сценарий"),
        ]
        .into_iter()
        .map(|(kind, phrases)| Entry {
            title: String::new(),
            phrases: phrases.into(),
            kind,
            content: String::new(),
        })
        .collect(),
    };
    let matches = library.command_matcher(false);
    assert!(library.command_matcher(true)("игра"));
    for phrase in ["про ЛЕД!", "Ещё", "игра", "сценарий", "лёд", ""] {
        assert_eq!(matches(phrase), library.command(phrase).is_some());
    }
    drop(library);
    assert!(matches("про лёд"));
}
