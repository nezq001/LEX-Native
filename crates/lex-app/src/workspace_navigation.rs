//! Explicit navigation inside LEX, independent of the app catalog and models.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Section {
    Home,
    Dictation,
    Conversation,
    History,
    News,
    Help,
    Organizer,
    Gaming,
    Developer,
    Settings,
    Web,
    Commands,
    Clipboard,
    Documents,
}

impl Section {
    const ALL: [Self; 14] = [
        Self::Home,
        Self::Dictation,
        Self::Conversation,
        Self::History,
        Self::News,
        Self::Help,
        Self::Organizer,
        Self::Gaming,
        Self::Developer,
        Self::Settings,
        Self::Web,
        Self::Commands,
        Self::Clipboard,
        Self::Documents,
    ];

    pub(crate) fn from_id(id: usize) -> Option<Self> {
        Self::ALL.get(id).copied()
    }

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Home => "Главная",
            Self::Dictation => "Диктовка",
            Self::Conversation => "Разговор",
            Self::History => "История",
            Self::News => "Новости",
            Self::Help => "Справка",
            Self::Organizer => "Дела и документы",
            Self::Gaming => "Gaming Copilot",
            Self::Developer => "Developer Hub",
            Self::Settings => "Настройки",
            Self::Web => "Веб-источники",
            Self::Commands => "Команды и сценарии",
            Self::Clipboard => "Буфер обмена",
            Self::Documents => "Библиотека документов",
        }
    }

    pub(crate) fn parse_wake(text: &str) -> Option<Self> {
        Self::request(text, true).flatten()
    }

    // The outer option distinguishes ordinary speech from a named Lex section request.
    pub(crate) fn request(text: &str, addressed_to_lex: bool) -> Option<Option<Self>> {
        let lower = text.to_lowercase().replace('ё', "е");
        let normalized = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let (verb, subject) = normalized.split_once(' ')?;
        if !matches!(verb, "открой" | "покажи" | "перейди" | "перейдем")
        {
            return None;
        }
        let subject = subject
            .strip_prefix("в ")
            .or_else(|| subject.strip_prefix("на "))
            .unwrap_or(subject);
        if subject == "раздел" {
            return Some(None);
        }
        let explicit = subject.strip_prefix("раздел ");
        let name = explicit.unwrap_or(subject);
        let scoped = [
            " в lex native",
            " в лекс натив",
            " в лексе",
            " в лекс",
            " в lex",
            " в лекса",
            " лекса",
            " лексе",
            " лекс",
            " lex",
        ]
        .into_iter()
        .find_map(|suffix| name.strip_suffix(suffix));
        if !addressed_to_lex && scoped.is_none() && explicit.is_none() {
            return None;
        }
        let name = scoped.unwrap_or(name);
        let section = match name {
            "главная" | "главную" | "главная страница" | "главную страницу" => {
                Some(Self::Home)
            }
            "диктовка" | "диктовку" => Some(Self::Dictation),
            "разговор" | "беседы" => Some(Self::Conversation),
            "история" | "историю" | "истории" | "история бесед" | "историю бесед" => {
                Some(Self::History)
            }
            // Vosk can inflect the label after the explicit "раздел" marker.
            "историей" if explicit.is_some() => Some(Self::History),
            "новости" | "новости lex" | "новости лекс" => Some(Self::News),
            "справка" | "справку" => Some(Self::Help),
            "дела и документы" | "задачи и заметки" => {
                Some(Self::Organizer)
            }
            "gaming copilot" | "игровой помощник" => Some(Self::Gaming),
            "developer hub" | "агенты" | "аи агенты" | "ai агенты" => {
                Some(Self::Developer)
            }
            "настройки" | "настроек" | "настройку" | "настройка" => {
                Some(Self::Settings)
            }
            "веб источники" | "последний веб ответ" => Some(Self::Web),
            "команды и сценарии" | "свои команды" => {
                Some(Self::Commands)
            }
            "буфер обмена" => Some(Self::Clipboard),
            "библиотека документов" | "библиотеку документов" => {
                Some(Self::Documents)
            }
            _ => None,
        };
        (explicit.is_some() || section.is_some()).then_some(section)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Result {
    Opened,
    FocusDenied,
    Unavailable,
}
