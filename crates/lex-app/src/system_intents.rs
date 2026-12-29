use std::io;

#[derive(Clone)]
pub(crate) enum Level {
    Read,
    Set(u8),
    Change(i16),
}

impl Level {
    pub fn apply(&self, current: u8) -> u8 {
        match *self {
            Self::Read => current,
            Self::Set(value) => value,
            Self::Change(delta) => (i16::from(current) + delta).clamp(0, 100) as u8,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowAction {
    Minimize,
    Maximize,
    Restore,
    Focus,
    Close,
    Left,
    Right,
}

#[derive(Clone)]
pub(crate) enum Action {
    Power(crate::power::Action),
    Clipboard(crate::clipboard::Action),
    File(crate::file_intents::Action),
    Explorer(crate::explorer_control::Action),
    Volume(Level),
    Mute(bool),
    Brightness(Level),
    Window(WindowAction, Option<String>),
}

pub(crate) fn number(text: &str) -> Option<u16> {
    if let Ok(value) = text.parse() {
        return Some(value);
    }
    let small = [
        "ноль один два три четыре пять шесть семь восемь девять десять одиннадцать двенадцать тринадцать четырнадцать пятнадцать шестнадцать семнадцать восемнадцать девятнадцать",
        "zero one two three four five six seven eight nine ten eleven twelve thirteen fourteen fifteen sixteen seventeen eighteen nineteen",
    ];
    let tens = [
        "двадцать тридцать сорок пятьдесят шестьдесят семьдесят восемьдесят девяносто",
        "twenty thirty forty fifty sixty seventy eighty ninety",
    ];
    let unit = |word: &str| {
        small
            .iter()
            .find_map(|list| list.split_whitespace().position(|entry| entry == word))
            .map(|i| i as u16)
    };
    if matches!(text, "сто" | "one hundred" | "hundred") {
        return Some(100);
    }
    if let Some(value) = unit(text) {
        return Some(value);
    }
    let (lead, rest) = text.split_once(' ').unwrap_or((text, ""));
    let base = tens
        .iter()
        .find_map(|list| list.split_whitespace().position(|entry| entry == lead))?;
    let units = if rest.is_empty() {
        0
    } else {
        unit(rest).filter(|value| (1..=9).contains(value))?
    };
    Some(20 + 10 * base as u16 + units)
}

fn percent(text: &str) -> Option<io::Result<u8>> {
    let arg = text
        .strip_prefix("на ")
        .or_else(|| text.strip_prefix("to "))
        .unwrap_or(text);
    let core = [" процентов", " процента", " процент", " percent"]
        .into_iter()
        .find_map(|suffix| arg.strip_suffix(suffix))
        .unwrap_or(arg);
    let value = number(core)?;
    Some(
        u8::try_from(value)
            .ok()
            .filter(|n| *n <= 100)
            .ok_or_else(|| io::Error::other("Уровень должен быть от 0 до 100%.")),
    )
}

pub(crate) fn parse(text: &str) -> Option<io::Result<Action>> {
    if let Some(action) = crate::power::parse(text) {
        return Some(Ok(Action::Power(action)));
    }
    if let Some(action) = crate::clipboard::parse(text) {
        return Some(action.map(Action::Clipboard));
    }
    if let Some(action) = crate::file_intents::parse(text) {
        return Some(action.map(Action::File));
    }
    let normalized = crate::custom_commands::key(text);
    let normalized = normalized
        .strip_prefix("пожалуйста ")
        .unwrap_or(&normalized);
    let normalized = normalized.strip_suffix(" пожалуйста").unwrap_or(normalized);
    let status = normalized
        .strip_suffix(" сейчас")
        .or_else(|| normalized.strip_prefix("сейчас "))
        .unwrap_or(normalized);
    use Action::*;
    use WindowAction::*;
    let action = match status {
        "какая громкость" | "текущая громкость" | "покажи громкость" | "current volume" => {
            Volume(Level::Read)
        }
        "громче" | "сделай громче" | "louder" => Volume(Level::Change(10)),
        "тише" | "сделай тише" | "quieter" => Volume(Level::Change(-10)),
        "выключи звук" | "отключи звук" | "mute sound" => Mute(true),
        "включи звук" | "unmute sound" => Mute(false),
        "какая яркость" | "текущая яркость" | "покажи яркость" | "current brightness" => {
            Brightness(Level::Read)
        }
        "ярче" | "сделай ярче" | "brighter" => Brightness(Level::Change(10)),
        "темнее" | "сделай темнее" | "dimmer" => Brightness(Level::Change(-10)),
        value => {
            let setting = ["установи ", "поставь ", "сделай ", "set "]
                .into_iter()
                .find_map(|prefix| value.strip_prefix(prefix))
                .unwrap_or(value);
            for (prefix, make) in [
                ("громкость ", Volume as fn(Level) -> Action),
                ("volume ", Volume),
                ("яркость ", Brightness),
                ("brightness ", Brightness),
            ] {
                if let Some(arg) = setting.strip_prefix(prefix).filter(|arg| !arg.is_empty()) {
                    if let Some(percent) = percent(arg) {
                        return Some(percent.map(|n| make(Level::Set(n))));
                    }
                }
            }
            // Preserve question and quotation routing for ordinary conversation.
            if text.trim_end().ends_with('?') {
                return None;
            }
            if [
                "окно влево",
                "перемести окно влево",
                "перемести окно в левую половину",
                "snap left",
            ]
            .contains(&value)
            {
                Window(Left, None)
            } else if [
                "окно вправо",
                "перемести окно вправо",
                "перемести окно в правую половину",
                "snap right",
            ]
            .contains(&value)
            {
                Window(Right, None)
            } else if let Some(target) = value.strip_prefix("перемести ").and_then(|arg| {
                arg.strip_suffix(" влево")
                    .map(|name| (Left, name))
                    .or_else(|| arg.strip_suffix(" вправо").map(|name| (Right, name)))
            }) {
                Window(target.0, name(target.1))
            } else {
                let (kind, target) = [
                    ("сверни", Minimize),
                    ("разверни", Maximize),
                    ("восстанови", Restore),
                    ("переключись на", Focus),
                    ("перейди в", Focus),
                    ("закрой окно", Close),
                    ("закрой текущее окно", Close),
                    ("закрой активное окно", Close),
                    ("закрой это окно", Close),
                    ("minimize", Minimize),
                    ("maximize", Maximize),
                    ("restore", Restore),
                    ("switch to", Focus),
                    ("close window", Close),
                    ("close this window", Close),
                ]
                .into_iter()
                .find_map(|(prefix, kind)| {
                    (value == prefix).then_some((kind, "")).or_else(|| {
                        value
                            .strip_prefix(prefix)
                            .and_then(|tail| tail.strip_prefix(' '))
                            .map(|tail| (kind, tail))
                    })
                })?;
                let target = name(target);
                if (kind == Focus && target.is_none())
                    || target
                        .as_ref()
                        .is_some_and(|name| name.split_whitespace().count() > 10)
                {
                    return None;
                }
                Window(kind, target)
            }
        }
    };
    Some(Ok(action))
}

fn name(target: &str) -> Option<String> {
    if matches!(
        target,
        "" | "окно"
            | "текущее окно"
            | "активное окно"
            | "это окно"
            | "window"
            | "the window"
            | "this window"
            | "current window"
    ) {
        return None;
    }
    let target = ["окно ", "the window ", "window "]
        .into_iter()
        .find_map(|prefix| target.strip_prefix(prefix))
        .unwrap_or(target);
    Some(target.trim_end_matches(" окно").into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_spoken_levels_and_rejects_out_of_range() {
        for text in [
            "громкость на пятьдесят шесть процентов",
            "Установи громкость 56%!",
            "set volume to fifty-six percent",
        ] {
            assert!(
                matches!(parse(text), Some(Ok(Action::Volume(Level::Set(56))))),
                "{text}"
            );
        }
        assert!(matches!(parse("яркость 101"), Some(Err(_))));
        assert!(parse("почему яркость меняется").is_none());
        assert!(matches!(
            parse("Какая громкость сейчас?"),
            Some(Ok(Action::Volume(Level::Read)))
        ));
        assert!(matches!(
            parse("Пожалуйста, яркость на 30"),
            Some(Ok(Action::Brightness(Level::Set(30))))
        ));
        assert_eq!(Level::Change(-10).apply(4), 0);
    }

    #[test]
    fn distinguishes_windows_from_application_close() {
        assert!(matches!(
            parse("закрой окно блокнота"),
            Some(Ok(Action::Window(WindowAction::Close, Some(_))))
        ));
        assert!(parse("закрой блокнот").is_none());
        assert!(parse("Как свернуть окно?").is_none());
        assert!(matches!(
            parse("перемести окно влево"),
            Some(Ok(Action::Window(WindowAction::Left, None)))
        ));
    }
}
