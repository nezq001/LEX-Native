use std::io;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Folder,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Location {
    Workspace,
    Desktop,
    Documents,
    Downloads,
}

#[derive(Clone)]
pub(crate) struct Target {
    pub name: String,
    pub location: Location,
}

#[derive(Clone)]
pub(crate) enum Action {
    Find(Kind, Target),
    Open(Kind, Target),
    Create(Kind, Target),
    Rename(Kind, Target, String),
    Recycle(Kind, Target),
}

pub(crate) fn parse_open(text: &str) -> Option<io::Result<Action>> {
    let text = text.trim();
    let lower = text.to_lowercase();
    let text = ["а теперь ", "теперь ", "а ещё ", "ещё "]
        .iter()
        .find(|prefix| lower.starts_with(**prefix))
        .and_then(|prefix| text.get(prefix.len()..))
        .unwrap_or(text);
    let (first, tail) = word(text);
    let text = if first.trim_end_matches(',').to_lowercase() == "пожалуйста" {
        tail
    } else {
        text
    };
    let (verb, rest) = word(text);
    let (modifier, tail) = word(rest);
    let action = verb.trim_end_matches(',').to_lowercase();
    if matches!(action.as_str(), "зайди" | "перейди") {
        if modifier.to_lowercase() == "в"
            && word(tail).0.trim_end_matches(',').to_lowercase() == "папку"
        {
            return parse(&format!("открой {tail}"));
        }
        return None;
    }
    if matches!(action.as_str(), "открой" | "открыть" | "откройте")
        && matches!(
            modifier.trim_end_matches(',').to_lowercase().as_str(),
            "мне" | "пожалуйста"
        )
    {
        return parse(&format!("открой {tail}"));
    }
    if matches!(
        verb.trim_end_matches(',').to_lowercase().as_str(),
        "открой" | "открыть" | "откройте"
    ) {
        parse(text)
    } else {
        None
    }
}

pub(crate) fn current_file_name(text: &str) -> Option<String> {
    let text = text.trim();
    if text.ends_with('?') {
        return None;
    }
    let (verb, title) = word(text.trim_end_matches(['.', '!', ',']));
    let (first, rest) = word(title);
    let title = if matches!(
        first.trim_end_matches(',').to_lowercase().as_str(),
        "мне" | "пожалуйста"
    ) {
        rest
    } else {
        title
    };
    if !matches!(
        verb.trim_end_matches(',').to_lowercase().as_str(),
        "открой" | "открыть" | "откройте"
    ) || split_location(title).1 != Location::Workspace
        || title.contains(['\\', '/', ':'])
        || open_chain(text).is_some()
    {
        return None;
    }
    name(title).ok()
}

pub(crate) fn open_chain(text: &str) -> Option<io::Result<Vec<Action>>> {
    fn split(text: &str) -> Option<(&str, &str)> {
        let (index, separator) = [" и затем ", " и потом ", " затем ", " потом "]
            .into_iter()
            .filter_map(|phrase| outside(text, phrase).map(|index| (index, phrase)))
            .min_by_key(|(index, _)| *index)?;
        Some((
            text[..index].trim_end_matches(',').trim_end(),
            &text[index + separator.len()..],
        ))
    }

    let (first, mut remaining) = split(text)?;
    let first = parse_open(first)?;
    Some((|| {
        let mut actions = vec![first?];
        loop {
            if actions.len() == 4 {
                return Err(io::Error::other(
                    "В цепочке можно указать до четырёх открытий.",
                ));
            }
            let (part, tail) =
                split(remaining).map_or((remaining, None), |(part, tail)| (part, Some(tail)));
            if !matches!(actions.last(), Some(Action::Open(Kind::Folder, _))) {
                return Err(io::Error::other(
                    "Каждый промежуточный шаг должен открывать папку.",
                ));
            }
            let action = parse_open(part).ok_or_else(|| {
                io::Error::other("После «затем» назовите файл или папку для открытия.")
            })??;
            if let Action::Open(_, target) = &action {
                if target.location != Location::Workspace
                    || std::path::Path::new(&target.name).is_absolute()
                {
                    return Err(io::Error::other(
                        "После первого шага укажите имена в открытой папке.",
                    ));
                }
            }
            actions.push(action);
            match tail {
                Some(tail) => remaining = tail,
                None => return Ok(actions),
            }
        }
    })())
}

pub(crate) fn parse(text: &str) -> Option<io::Result<Action>> {
    let text = text.trim();
    let (verb, rest) = word(text);
    let verb = verb.trim_end_matches(',').to_lowercase();
    if !matches!(
        verb.as_str(),
        "найди"
            | "открой"
            | "открыть"
            | "откройте"
            | "создай"
            | "переименуй"
            | "удали"
            | "отправь"
            | "перемести"
    ) {
        return None;
    }
    let (kind, rest) = word(rest);
    let kind = match kind.trim_end_matches(',').to_lowercase().as_str() {
        "файл" => Kind::File,
        "папку" => Kind::Folder,
        _ => return None,
    };
    let rest = rest.trim_end_matches(['.', '!', '?']).trim_end();
    if text.ends_with('?') {
        return None;
    }
    if matches!(verb.as_str(), "отправь" | "перемести")
        && !rest.to_lowercase().ends_with(" в корзину")
    {
        return None;
    }
    let rest = if matches!(verb.as_str(), "удали" | "отправь" | "перемести")
        && rest.to_lowercase().ends_with(" в корзину")
    {
        &rest[..rest.len() - " в корзину".len()]
    } else {
        rest
    };
    Some((|| {
        let (rest, location) = split_location(rest);
        let (source, destination) = if verb == "переименуй" {
            let index = outside(rest, " в ").ok_or_else(|| {
                io::Error::other("Скажите «переименуй файл старое имя в новое имя».")
            })?;
            let (source, source_location) = split_location(&rest[..index]);
            if source_location != Location::Workspace
                && location != Location::Workspace
                && source_location != location
            {
                return Err(io::Error::other("Укажите одну папку для переименования."));
            }
            (
                Target {
                    name: name(source)?,
                    location: if source_location == Location::Workspace {
                        location
                    } else {
                        source_location
                    },
                },
                Some(name(&rest[index + " в ".len()..])?),
            )
        } else {
            (
                Target {
                    name: name(rest)?,
                    location,
                },
                None,
            )
        };
        Ok(match verb.as_str() {
            "найди" => Action::Find(kind, source),
            "открой" | "открыть" | "откройте" => Action::Open(kind, source),
            "создай" => Action::Create(kind, source),
            "переименуй" => {
                Action::Rename(kind, source, destination.expect("rename name"))
            }
            _ => Action::Recycle(kind, source),
        })
    })())
}

// An exact filesystem name is always tried before this alternate spelling.
pub(crate) fn folder_number_alias(name: &str) -> Option<String> {
    std::iter::once(0)
        .chain(
            name.match_indices(char::is_whitespace)
                .map(|(index, _)| index),
        )
        .find_map(|index| {
            let (prefix, tail) = name.split_at(index);
            let words = tail
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
            if !words.chars().any(|ch| ('а'..='я').contains(&ch)) {
                return None;
            }
            let value = crate::spoken_numbers::parse(&words, true)?;
            let prefix = prefix.trim_end();
            Some(if prefix.is_empty() {
                value.to_string()
            } else {
                format!("{prefix} {value}")
            })
        })
}

fn word(text: &str) -> (&str, &str) {
    text.split_once(char::is_whitespace)
        .map_or((text, ""), |(first, tail)| (first, tail.trim_start()))
}

fn split_location(text: &str) -> (&str, Location) {
    let text = text.trim();
    for (suffix, place) in [
        (" на рабочем столе", Location::Desktop),
        (" с рабочего стола", Location::Desktop),
        (" в документах", Location::Documents),
        (" из документов", Location::Documents),
        (" в загрузках", Location::Downloads),
        (" из загрузок", Location::Downloads),
        (" в рабочей папке", Location::Workspace),
    ] {
        if let Some(index) = outside(text, suffix) {
            if index + suffix.len() == text.len() {
                return (&text[..index], place);
            }
        }
    }
    (text, Location::Workspace)
}

fn outside(text: &str, needle: &str) -> Option<usize> {
    let mut quote = None;
    for (i, c) in text.char_indices() {
        match (quote, c) {
            (Some(end), c) if end == c => quote = None,
            (None, '"' | '«' | '“') => {
                quote = Some(match c {
                    '«' => '»',
                    '“' => '”',
                    _ => '"',
                })
            }
            (None, ' ')
                if text
                    .get(i..i + needle.len())
                    .is_some_and(|value| value.to_lowercase() == needle) =>
            {
                return Some(i)
            }
            _ => (),
        }
    }
    None
}

fn name(text: &str) -> io::Result<String> {
    let text = text.trim();
    let name = match text.chars().next() {
        Some('"') => text
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"')),
        Some('«') => text
            .strip_prefix('«')
            .and_then(|text| text.strip_suffix('»')),
        Some('“') => text
            .strip_prefix('“')
            .and_then(|text| text.strip_suffix('”')),
        _ => Some(text),
    }
    .filter(|name| !name.is_empty() && !name.contains(['"', '«', '»', '“', '”']))
    .ok_or_else(|| {
        io::Error::other(
            "Укажите имя или полный локальный путь. Имя с пробелами можно взять в кавычки.",
        )
    })?;
    if name == text && !name.contains(['\\', '/', ':']) {
        if let Some(index) = outside(name, " точка ") {
            return Ok(format!(
                "{}.{}",
                &name[..index],
                &name[index + " точка ".len()..]
            ));
        }
    }
    Ok(name.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn spoken_year_at_end_of_folder_name_has_a_numeric_alias() {
        use super::folder_number_alias;
        assert_eq!(
            folder_number_alias("Архив две тысячи двадцать шесть").as_deref(),
            Some("Архив 2026")
        );
        assert_eq!(
            folder_number_alias("Мой Архив две тысячи двадцать шестой").as_deref(),
            Some("Мой Архив 2026")
        );
        assert_eq!(folder_number_alias("Архив 2026"), None);
        assert_eq!(folder_number_alias("Архив две тысячи документов"), None);
    }

    use super::*;
    #[test]
    fn implicit_file_intent_accepts_a_title_and_rejects_paths_and_questions() {
        assert_eq!(current_file_name("Открой отчёт.").as_deref(), Some("отчёт"));
        assert_eq!(
            current_file_name("Открой, отчёт.").as_deref(),
            Some("отчёт")
        );
        assert_eq!(
            current_file_name("Открой мне отчёт.").as_deref(),
            Some("отчёт")
        );
        assert_eq!(
            current_file_name("Открой «Мой отчёт»").as_deref(),
            Some("Мой отчёт")
        );
        for text in [
            "Открой отчёт?",
            "Открой отчёт из загрузок",
            "Открой ../отчёт",
            "Открой папку Архив, затем открой файл отчёт",
        ] {
            assert!(current_file_name(text).is_none(), "{text}");
        }
    }

    #[test]
    fn chains_only_local_open_steps_and_checks_the_whole_request() {
        let actions = open_chain("Открой папку «Game, затем тест», затем зайди в папку Архив и потом открой файл заметка.").unwrap().unwrap();
        assert!(
            matches!(actions.as_slice(), [Action::Open(Kind::Folder, first), Action::Open(Kind::Folder, second), Action::Open(Kind::File, last)]
            if first.name == "Game, затем тест" && second.name == "Архив" && last.name == "заметка")
        );
        assert!(open_chain("Открой папку Game, затем выключи компьютер")
            .unwrap()
            .is_err());
        assert!(open_chain("Открой файл заметка, затем открой папку Архив")
            .unwrap()
            .is_err());
        assert!(
            open_chain("Открой папку Game, затем открой папку Фото на рабочем столе")
                .unwrap()
                .is_err()
        );
        assert!(open_chain("Открой папку «Game затем тест»").is_none());
        assert!(open_chain("Открой папку а затем открой папку б затем открой папку в затем открой папку г затем открой папку д").unwrap().is_err());
    }

    #[test]
    fn keeps_path_case_and_resolves_names_inside_quotes() {
        assert!(
            matches!(parse(r#"Переименуй файл "C:\Путь в папку\Черновик.TXT" в "Новый.TXT""#),
            Some(Ok(Action::Rename(Kind::File, target, name))) if target.name == r"C:\Путь в папку\Черновик.TXT" && name == "Новый.TXT")
        );
        assert!(
            matches!(parse("найди папку «Отчёты в загрузках» в документах"),
            Some(Ok(Action::Find(Kind::Folder, target))) if target.name == "Отчёты в загрузках" && target.location == Location::Documents)
        );
        assert!(matches!(parse("создай файл план точка txt."),
            Some(Ok(Action::Create(Kind::File, target))) if target.name == "план.txt"));
        assert!(matches!(
            parse_open("Открой файл, отчёт точка pdf из загрузок."),
            Some(Ok(Action::Open(Kind::File, target)))
                if target.name == "отчёт.pdf" && target.location == Location::Downloads
        ));
        assert!(matches!(
            parse_open("Открой папку «Архив в корзину»"),
            Some(Ok(Action::Open(Kind::Folder, target))) if target.name == "Архив в корзину"
        ));
        assert!(matches!(parse_open("Открой файл"), Some(Err(_))));
        assert!(parse_open("Как открыть файл?").is_none());
        assert!(parse_open("открой Discord").is_none());
        assert!(matches!(parse_open("Пожалуйста, зайди в папку Game"),
            Some(Ok(Action::Open(Kind::Folder, target))) if target.name == "Game"));
        assert!(matches!(parse_open("Открой мне файл заметка"),
            Some(Ok(Action::Open(Kind::File, target))) if target.name == "заметка"));
        assert!(parse("Как удалить файл?").is_none());
        assert!(parse("отправь файл отчёт в Telegram").is_none());
    }
}
