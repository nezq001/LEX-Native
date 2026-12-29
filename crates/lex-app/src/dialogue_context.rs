//! Conversation persistence and bounded LLM context, independent of presentation.
use crate::{legacy_chats, profile};
use lex_llm::Message;
use serde::{Deserialize, Serialize};
use std::{
    io,
    path::{Path, PathBuf},
};

const LIMIT: usize = 100;
const MAX_CHATS: usize = 200;

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Archive {
    pub(crate) active: Option<usize>,
    pub(crate) chats: Vec<Conversation>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Conversation {
    pub(crate) title: String,
    pub(crate) turns: Vec<Turn>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) legacy_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    active_at: Option<u64>,
}

impl Conversation {
    pub(crate) fn started_at(&self) -> Option<u64> {
        self.started_at
    }

    pub(crate) fn last_activity_at(&self) -> Option<u64> {
        self.active_at.or_else(|| self.started_at())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Turn {
    pub(crate) request: String,
    pub(crate) answer: String,
    pub(crate) dialogue: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) sources: Vec<Source>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Source {
    pub(crate) title: String,
    pub(crate) url: String,
}

pub(crate) enum Finish {
    Stored,
    Full,
}

pub(crate) struct Service {
    archive: Archive,
    path: PathBuf,
    error: Option<String>,
    pending: Option<(String, bool)>,
}

impl Service {
    pub(crate) fn open(path: PathBuf) -> Self {
        let (mut archive, error) = match profile::read::<Archive>(&path) {
            Ok(archive) => (archive, None),
            Err(error) => (
                Archive::default(),
                Some(format!("Архив бесед недоступен: {error}")),
            ),
        };
        if archive
            .active
            .is_some_and(|index| index >= archive.chats.len())
        {
            archive.active = None;
        }
        Self {
            archive,
            path,
            error,
            pending: None,
        }
    }
    pub(crate) fn archive(&self) -> &Archive {
        &self.archive
    }
    pub(crate) fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }
    pub(crate) fn busy(&self) -> bool {
        self.pending.is_some()
    }
    pub(crate) fn pending_request(&self) -> Option<&str> {
        self.pending.as_ref().map(|(request, _)| request.as_str())
    }
    pub(crate) fn begin(&mut self, request: String, dialogue: bool) {
        self.pending = Some((request, dialogue));
    }
    pub(crate) fn cancel(&mut self) -> bool {
        self.pending.take().is_some()
    }

    pub(crate) fn finish(&mut self, answer: &str) -> io::Result<Option<Finish>> {
        let Some((request, dialogue)) = self.pending.take() else {
            return Ok(None);
        };
        let mut archive = self.archive.clone();
        let completed_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|time| time.as_secs());
        let index = if let Some(index) = archive.active {
            index
        } else if archive.chats.len() < MAX_CHATS {
            let title = request
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(70)
                .collect();
            let index = archive.chats.len();
            archive.chats.push(Conversation {
                title,
                turns: Vec::new(),
                legacy_id: None,
                started_at: completed_at,
                active_at: None,
            });
            archive.active = Some(index);
            index
        } else {
            return Ok(Some(Finish::Full));
        };
        let chat = &mut archive.chats[index];
        if let Some(completed_at) = completed_at {
            chat.active_at = Some(completed_at);
        }
        let turns = &mut chat.turns;
        turns.push(Turn {
            request,
            answer: answer.chars().take(12_000).collect(),
            dialogue,
            sources: Vec::new(),
        });
        if turns.len() > LIMIT {
            turns.remove(0);
        }
        self.save(archive)?;
        Ok(Some(Finish::Stored))
    }

    pub(crate) fn import(&mut self, source: &Path) -> io::Result<(usize, usize)> {
        let sessions = legacy_chats::read(source)?;
        let mut archive = self.archive.clone();
        let mut imported = 0;
        let mut existing = 0;
        for session in sessions {
            if archive
                .chats
                .iter()
                .any(|chat| chat.legacy_id.as_deref() == Some(&session.id))
            {
                existing += 1;
                continue;
            }
            let mut pairs = session.messages.chunks_exact(2);
            let mut turns = Vec::new();
            for pair in &mut pairs {
                let [(user, request, _), (assistant, answer, refs)] = pair else {
                    unreachable!()
                };
                if user != "user" || assistant != "assistant" {
                    return Err(io::Error::other(
                        "Неожиданный порядок сообщений в архиве Python.",
                    ));
                }
                turns.push(Turn {
                    request: request.clone(),
                    answer: answer.clone(),
                    dialogue: true,
                    sources: serde_json::from_str(refs).unwrap_or_default(),
                });
            }
            if !pairs.remainder().is_empty() {
                return Err(io::Error::other(
                    "В архиве Python есть незавершённая пара сообщений.",
                ));
            }
            if archive.chats.len() >= MAX_CHATS {
                return Err(io::Error::other("Архив Native заполнен."));
            }
            archive.chats.push(Conversation {
                title: session.title,
                turns,
                legacy_id: Some(session.id),
                started_at: None,
                active_at: None,
            });
            imported += 1;
        }
        if imported > 0 {
            self.save(archive)?;
        }
        Ok((imported, existing))
    }

    pub(crate) fn select(&mut self, index: Option<usize>) -> io::Result<bool> {
        if self.busy() || index.is_some_and(|index| index >= self.archive.chats.len()) {
            return Ok(false);
        }
        let mut archive = self.archive.clone();
        archive.active = index;
        self.save(archive)?;
        Ok(true)
    }

    pub(crate) fn context(&self) -> Vec<Message> {
        let Some(chat) = self
            .archive
            .active
            .and_then(|index| self.archive.chats.get(index))
        else {
            return Vec::new();
        };
        let mut turns: Vec<_> = chat
            .turns
            .iter()
            .rev()
            .filter(|turn| turn.dialogue)
            .take(3)
            .collect();
        turns.reverse();
        turns
            .into_iter()
            .flat_map(|turn| {
                [
                    Message {
                        role: "user",
                        content: turn.request.clone(),
                    },
                    Message {
                        role: "assistant",
                        content: turn.answer.clone(),
                    },
                ]
            })
            .collect()
    }

    fn save(&mut self, archive: Archive) -> io::Result<()> {
        if let Some(error) = &self.error {
            return Err(io::Error::other(error.clone()));
        }
        profile::write(&self.path, &archive)?;
        self.archive = archive;
        Ok(())
    }
}

/// Runtime context for voice/CLI turns; the archive remains the durable source.
#[derive(Default)]
pub(crate) struct Context {
    messages: Vec<Message>,
}
impl Context {
    pub(crate) fn messages(&self) -> &[Message] {
        &self.messages
    }
    pub(crate) fn replace(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }
    pub(crate) fn complete(&mut self, request: String, answer: String) {
        self.messages.extend([
            Message {
                role: "user",
                content: request,
            },
            Message {
                role: "assistant",
                content: answer,
            },
        ]);
        if self.messages.len() > 6 {
            self.messages.drain(..2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_profile::TestProfile;

    #[test]
    fn transient_context_keeps_three_completed_pairs_and_replaces_on_switch() {
        let mut context = Context::default();
        for n in 0..5 {
            context.complete(format!("вопрос {n}"), format!("ответ {n}"));
        }
        assert_eq!(context.messages().len(), 6);
        assert_eq!(context.messages()[0].content, "вопрос 2");
        assert_eq!(context.messages()[5].content, "ответ 4");
        context.replace(Vec::new());
        assert!(context.messages().is_empty());
    }

    #[test]
    fn archive_filters_commands_and_restores_context_after_reopen() {
        let dir = TestProfile::new();
        let path = dir.path().join("conversations.json");
        let mut service = Service::open(path.clone());
        for n in 0..5 {
            service.begin(format!("вопрос {n}"), true);
            assert!(matches!(
                service.finish(&format!("ответ {n}")).unwrap(),
                Some(Finish::Stored)
            ));
            service.begin("Открой Steam".into(), false);
            service.finish("Запуск передан Windows").unwrap();
        }
        let restored = Service::open(path);
        let context = restored.context();
        assert_eq!(context.len(), 6);
        assert_eq!(context[0].content, "вопрос 2");
        assert_eq!(restored.archive().chats[0].turns.len(), 10);
        assert!(restored.archive().chats[0].started_at().is_some());
        assert!(
            restored.archive().chats[0].last_activity_at()
                >= restored.archive().chats[0].started_at()
        );
    }

    #[test]
    fn older_conversations_have_no_invented_start_date() {
        let archive: Archive =
            serde_json::from_str(r#"{"active":0,"chats":[{"title":"Старая беседа","turns":[]}]}"#)
                .unwrap();
        assert_eq!(archive.chats[0].started_at(), None);
        assert_eq!(archive.chats[0].last_activity_at(), None);
    }

    #[test]
    fn cancellation_and_busy_selection_do_not_leak_into_other_conversations() {
        let dir = TestProfile::new();
        let mut service = Service::open(dir.path().join("conversations.json"));
        service.begin("Первая беседа".into(), true);
        service.finish("Первый ответ").unwrap();
        service.begin("не сохранять".into(), true);
        assert!(!service.select(None).unwrap());
        assert!(service.cancel());
        assert!(service.finish("поздний ответ").unwrap().is_none());
        assert!(service.select(None).unwrap());
        assert!(service.context().is_empty());
        service.begin("Вторая беседа".into(), true);
        service.finish("Второй ответ").unwrap();
        assert!(service.select(Some(0)).unwrap());
        assert_eq!(service.context()[0].content, "Первая беседа");
        assert!(!service.select(Some(99)).unwrap());
        assert_eq!(service.archive().chats.len(), 2);
    }

    #[test]
    fn unreadable_archive_is_never_overwritten() {
        let dir = TestProfile::new();
        let path = dir.path().join("conversations.json");
        std::fs::write(&path, b"{invalid").unwrap();
        let mut service = Service::open(path.clone());
        assert!(service.error().is_some());
        service.begin("запрос".into(), true);
        assert!(service.finish("ответ").is_err());
        assert!(!service.busy());
        assert!(service.archive().chats.is_empty());
        assert_eq!(std::fs::read(path).unwrap(), b"{invalid");
    }

    #[test]
    fn old_schema_sources_and_invalid_active_index_remain_compatible() {
        let dir = TestProfile::new();
        let path = dir.path().join("conversations.json");
        let data = r#"{"active":9,"chats":[{"title":"Старая беседа","turns":[{"request":"вопрос","answer":"ответ","dialogue":true,"sources":[{"title":"источник","url":"https://example.org"}]}]}]}"#;
        std::fs::write(&path, data).unwrap();
        let mut service = Service::open(path.clone());
        assert_eq!(service.archive().active, None);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), data);
        assert!(service.select(Some(0)).unwrap());
        let reopened = Service::open(path);
        assert_eq!(
            reopened.archive().chats[0].turns[0].sources[0].title,
            "источник"
        );
        assert_eq!(reopened.context()[1].content, "ответ");
    }

    #[test]
    fn failed_save_does_not_replace_in_memory_archive() {
        let dir = TestProfile::new();
        let path = dir.path().join("conversations.json");
        let mut service = Service::open(path.clone());
        std::fs::create_dir(&path).unwrap();
        service.begin("запрос".into(), true);
        assert!(service.finish("ответ").is_err());
        assert!(service.archive().chats.is_empty());
        assert!(!service.busy());
    }

    #[test]
    fn history_limits_and_full_archive_preserve_existing_data() {
        let dir = TestProfile::new();
        let path = dir.path().join("conversations.json");
        let mut service = Service::open(path.clone());
        service.archive = Archive {
            active: Some(0),
            chats: vec![
                Conversation {
                    title: "Существующая".into(),
                    turns: (0..100)
                        .map(|n| Turn {
                            request: n.to_string(),
                            answer: "ответ".into(),
                            dialogue: true,
                            sources: Vec::new()
                        })
                        .collect(),
                    legacy_id: None,
                    started_at: None,
                    active_at: None,
                };
                200
            ],
        };
        service.begin("Последний запрос".into(), true);
        service.finish(&"я".repeat(12_001)).unwrap();
        assert_eq!(service.archive.chats[0].turns.len(), 100);
        assert_eq!(service.archive.chats[0].turns[0].request, "1");
        assert_eq!(
            service.archive.chats[0].turns[99].answer.chars().count(),
            12_000
        );
        assert!(service.select(None).unwrap());
        let before = std::fs::read(&path).unwrap();
        service.begin("Нет места для новой беседы".into(), true);
        assert!(matches!(
            service.finish("ответ").unwrap(),
            Some(Finish::Full)
        ));
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(!service.busy());
    }

    #[test]
    #[ignore = "requires explicit synthetic legacy SQLite fixture on Windows"]
    fn windows_dialogue_context_import_legacy_archive() -> io::Result<()> {
        let source = PathBuf::from(
            std::env::var_os("LEX_CONTEXT_LEGACY_FIXTURE")
                .ok_or_else(|| io::Error::other("legacy fixture must be explicit"))?,
        );
        let profile = TestProfile::new();
        let path = profile.path().join("conversations.json");
        let mut service = Service::open(path.clone());
        assert_eq!(service.import(&source)?, (1, 0));
        let saved = std::fs::read(&path)?;
        assert_eq!(service.import(&source)?, (0, 1));
        assert_eq!(std::fs::read(&path)?, saved);
        assert!(service.select(Some(0))?);
        let restored = Service::open(path);
        assert_eq!(restored.context()[0].content, "Тестовый вопрос Python");
        assert_eq!(
            restored.archive.chats[0].legacy_id.as_deref(),
            Some("qa-context")
        );
        assert_eq!(
            restored.archive.chats[0].turns[0].sources[0].url,
            "https://example.org/source"
        );
        Ok(())
    }
}
