use crate::custom_commands::{key, Entry, Kind};

#[derive(Clone)]
pub(crate) enum Action {
    Send(String),
    Page(usize),
}

pub(crate) struct Item {
    pub label: String,
    search: String,
    pub action: Action,
}

impl Item {
    fn new(group: &str, title: &str, aliases: &str, action: Action) -> Self {
        let label = format!("{group}  ·  {title}");
        Self {
            search: key(&format!("{title} {aliases} {group}")),
            label,
            action,
        }
    }
}

pub(crate) fn index(
    apps: &[String],
    custom: &[Entry],
    pages: &[(&str, usize)],
    recent: &[String],
) -> Vec<Item> {
    let mut items = Vec::new();
    for phrase in recent {
        items.push(Item::new(
            "Недавние",
            phrase,
            "",
            Action::Send(phrase.clone()),
        ));
    }
    for &(title, phrase) in &[
        ("Открытые окна", "покажи окна"),
        ("Текущая громкость", "какая громкость"),
        ("Текущая яркость", "какая яркость"),
        ("Список заметок", "покажи заметки"),
        ("Список задач", "покажи задачи"),
        ("Список напоминаний", "покажи напоминания"),
    ] {
        items.push(Item::new(
            "Система",
            title,
            phrase,
            Action::Send(phrase.into()),
        ));
    }
    for &(title, id) in pages {
        items.push(Item::new("Lex", title, "", Action::Page(id)));
    }
    for id in apps {
        let title = match id.as_str() {
            "notepad" => "Блокнот",
            "calculator" => "Калькулятор",
            _ => id,
        };
        items.push(Item::new(
            "Приложения",
            &format!("Открыть {title}"),
            id,
            Action::Send(format!("открой {id}")),
        ));
    }
    for entry in custom {
        let Some(phrase) = entry.phrases().next() else {
            continue;
        };
        let (group, command) = if entry.kind == Kind::Alias {
            ("Приложения", format!("открой {phrase}"))
        } else {
            ("Сценарии и команды", phrase)
        };
        let title: String = entry
            .title
            .chars()
            .filter(|c| !c.is_control())
            .take(96)
            .collect();
        items.push(Item::new(
            group,
            &title,
            &entry.phrases,
            Action::Send(command),
        ));
    }
    items
}

pub(crate) fn search(items: &[Item], query: &str) -> Vec<usize> {
    let query = key(query);
    let limit = if query.is_empty() { 7 } else { 40 };
    let mut matches: Vec<_> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let rank = if query.is_empty() || item.search.starts_with(&query) {
                0
            } else if query.split_whitespace().all(|token| {
                item.search
                    .split_whitespace()
                    .any(|word| word.starts_with(token))
            }) {
                1
            } else if item.search.contains(&query) {
                2
            } else {
                return None;
            };
            Some((rank, index))
        })
        .collect();
    matches.sort_unstable();
    matches
        .into_iter()
        .take(limit)
        .map(|(_, index)| index)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{index, search};

    #[test]
    fn searches_registered_actions_and_limits_results() {
        let apps: Vec<_> = (0..600).map(|n| format!("app-{n}")).collect();
        let items = index(&apps, &[], &[("Настройки", 109)], &[]);
        assert_eq!(search(&items, "").len(), 7);
        assert_eq!(search(&items, "app").len(), 40);
        assert_eq!(search(&items, "настр"), [6]);
        assert_eq!(search(&items, "тек гром"), [1]);
        assert!(search(&items, "powershell -enc").is_empty());
    }

    #[test]
    fn recent_commands_are_available_in_search_and_default_results() {
        let items = index(&[], &[], &[], &["открой блокнот".into()]);
        assert_eq!(search(&items, "")[0], 0);
        assert_eq!(search(&items, "блокно"), [0]);
    }
}
