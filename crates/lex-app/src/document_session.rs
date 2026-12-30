use crate::{
    documents::{self, Library, Source},
    documents_page::{self, Action, View},
    profile,
};
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task::JoinHandle;
use windows::Win32::Foundation::HWND;

pub(crate) struct Session {
    path: PathBuf,
    library: Arc<Library>,
    view: View,
    blocked: bool,
    job: Option<JoinHandle<io::Result<Outcome>>>,
    pending_answer: Option<(String, Vec<Source>)>,
    using_model: bool,
    sources: Vec<Source>,
}

enum Outcome {
    Updated(Box<Library>, String),
    Answer(String, Vec<Source>),
    Found(String, bool, Vec<Source>),
}

impl Session {
    pub(crate) fn new(profile: &Path, view: View) -> Self {
        let path = profile.join("documents.json");
        let (library, status, blocked) = match profile::read::<Library>(&path) {
            Ok(library) => (
                library,
                "Добавьте локальную папку и обновите индекс.".into(),
                false,
            ),
            Err(error) => (
                Library::default(),
                format!("Индекс не удалось прочитать: {error}"),
                true,
            ),
        };
        view.change(|value| {
            value.roots = library.paths();
            value.status = status;
        });
        Self {
            path,
            library: Arc::new(library),
            view,
            job: None,
            pending_answer: None,
            using_model: false,
            sources: Vec::new(),
            blocked,
        }
    }

    pub(crate) fn busy(&self) -> bool {
        self.job.is_some() || self.needs_model()
    }

    pub(crate) fn needs_model(&self) -> bool {
        self.pending_answer.is_some()
    }

    pub(crate) fn generating(&self) -> bool {
        self.using_model && self.job.as_ref().is_some_and(|job| !job.is_finished())
    }

    pub(crate) fn dispatch(&mut self, action: Action) {
        if self.blocked || self.busy() {
            return;
        }
        if let Action::Open(index, window) = action {
            if let Some(source) = self
                .sources
                .get(index)
                .filter(|source| self.library.validate(source))
            {
                documents_page::open(HWND(window), &documents::original_path(&source.path));
            } else {
                self.view.change(|state| {
                    state.status = "Источник изменился или недоступен. Обновите индекс.".into()
                });
            }
            return;
        }
        self.sources.clear();
        self.view.change(|state| {
            state.busy = true;
            state.status = "Работаю с локальным индексом…".into();
            state.sources.clear();
            state.output.clear();
        });
        let library = self.library.clone();
        match action {
            Action::Search(question, answer) => {
                // Searches never use the web or cloud dialogue route.
                self.job = Some(tokio::task::spawn_blocking(move || {
                    let question = question.trim().to_owned();
                    if question.is_empty() {
                        return Err(io::Error::other("Введите поисковый запрос."));
                    }
                    let hits = library.search(&question);
                    Ok(Outcome::Found(question, answer, hits))
                }));
            }
            action => {
                let path = self.path.clone();
                self.job = Some(tokio::task::spawn_blocking(move || {
                    let mut library = (*library).clone();
                    let status = match action {
                        Action::Add(folder) => {
                            let index = library.add(&folder)?;
                            library.index(index)?
                        }
                        Action::Index(index) => library.index(index)?,
                        Action::Remove(index) => {
                            library.remove(index)?;
                            "Папка исключена из индекса.".into()
                        }
                        Action::Import => {
                            let base = std::env::var_os("LOCALAPPDATA")
                                .ok_or_else(|| io::Error::other("Профиль Windows недоступен."))?;
                            let archive = PathBuf::from(base).join("Lex/documents.sqlite3");
                            let folders = crate::legacy_chats::document_roots(&archive)?;
                            let mut count = 0;
                            let mut skipped = 0;
                            for folder in folders {
                                match library.add(&folder) {
                                    Ok(_) => count += 1,
                                    Err(_) => skipped += 1,
                                }
                            }
                            format!("Доступных папок из Python: {count}, пропущено: {skipped}. Для выбранной папки нажмите «Обновить индекс».")
                        }
                        _ => unreachable!("query is handled separately"),
                    };
                    profile::write(&path, &library)?;
                    Ok(Outcome::Updated(Box::new(library), status))
                }));
            }
        }
    }

    pub(crate) async fn update(&mut self, engine: Option<&lex_llm::Engine>, unavailable: bool) {
        if self.needs_model() && (engine.is_some() || unavailable) {
            let (question, hits) = self.pending_answer.take().expect("checked answer");
            self.answer(question, true, hits, engine);
            return;
        }
        if !self.job.as_ref().is_some_and(JoinHandle::is_finished) {
            return;
        }
        let job = self.job.take().expect("completed document job");
        self.using_model = false;
        match job
            .await
            .map_err(io::Error::other)
            .and_then(|result| result)
        {
            Ok(Outcome::Found(question, answer, hits)) => {
                if answer && !hits.is_empty() && engine.is_none() && !unavailable {
                    self.pending_answer = Some((question, hits));
                    self.view
                        .change(|state| state.status = "Загружаю локальную модель…".into());
                } else {
                    self.answer(question, answer, hits, engine);
                }
            }
            Ok(Outcome::Updated(library, status)) => {
                self.library = Arc::from(library);
                self.view.change(|state| {
                    state.busy = false;
                    state.roots = self.library.paths();
                    state.status = status;
                });
            }
            Ok(Outcome::Answer(output, sources)) => {
                self.sources = sources;
                self.view.change(|state| {
                    state.busy = false;
                    state.status = "Локальная библиотека".into();
                    state.output = output;
                    state.sources = self.sources.clone();
                });
            }
            Err(error) => self.view.change(|state| {
                state.busy = false;
                state.status = format!("Библиотека: {error}");
            }),
        }
    }

    fn answer(
        &mut self,
        question: String,
        answer: bool,
        hits: Vec<Source>,
        engine: Option<&lex_llm::Engine>,
    ) {
        let library = self.library.clone();
        let generation = if answer && !hits.is_empty() {
            let snippets = hits
                .iter()
                .take(4)
                .map(|source| source.text.clone())
                .collect::<Vec<_>>();
            engine.and_then(|engine| engine.grounded_answer(&question, &snippets).ok())
        } else {
            None
        };
        let limit = if generation.is_some() { 4 } else { hits.len() };
        self.using_model = generation.is_some();
        self.job = Some(tokio::spawn(async move {
            let mut raw = String::new();
            if let Some(mut generation) = generation {
                raw = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                    let mut text = String::new();
                    while let Some(event) = generation.next().await {
                        match event {
                            lex_llm::Event::Text(delta) => text.push_str(&delta),
                            lex_llm::Event::Done { .. } => return text,
                            lex_llm::Event::Failed(_) => break,
                        }
                    }
                    String::new()
                })
                .await
                .unwrap_or_default();
            }
            let hits: Vec<_> = hits.into_iter().take(limit).collect();
            if hits.is_empty() {
                return Ok(Outcome::Answer(
                    "Совпадений нет. Проверьте запрос или обновите индекс.".into(),
                    hits,
                ));
            }
            if hits.iter().any(|source| !library.validate(source)) {
                return Err(io::Error::other(
                    "Документы изменились. Обновите индекс и повторите запрос.",
                ));
            }
            let numbered = hits
                .iter()
                .enumerate()
                .map(|(i, source)| {
                    format!("[{}] {}\n{}", i + 1, source.label(), source.text.trim())
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            let prefix = if answer && verified(&raw, hits.len()) {
                format!("{}\n\nИсточники\n\n", raw.trim())
            } else if answer {
                "Локальная модель не дала ответа со ссылками. Найденные фрагменты\n\n".into()
            } else {
                String::new()
            };
            Ok(Outcome::Answer(prefix + &numbered, hits))
        }));
    }
}

fn verified(text: &str, count: usize) -> bool {
    let text = text.trim();
    !text.is_empty()
        && text.chars().count() <= 1200
        && !text.contains("://")
        && !text.contains("www.")
        && text.contains('[')
        && text.split('[').skip(1).all(|part| {
            part.split_once(']')
                .and_then(|(n, _)| n.parse::<usize>().ok())
                .is_some_and(|n| (1..=count).contains(&n))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn grounded_document_answer_waits_for_cold_model_and_falls_back_on_failure() {
        let profile = crate::test_profile::TestProfile::new();
        let folder = profile.path().join("sample_documents");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("sample.txt"), "winterstorm forecast").unwrap();
        let mut library = Library::default();
        let index = library.add(&folder).unwrap();
        library.index(index).unwrap();
        profile::write(&profile.path().join("documents.json"), &library).unwrap();
        let mut session = Session::new(profile.path(), View::default());
        let question = "winterstorm".to_owned();
        session.dispatch(Action::Search(question, true));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !session.needs_model() {
                session.update(None, false).await;
                tokio::task::yield_now().await;
            }
            assert!(session.busy());
            assert!(session.sources.is_empty());
            session.update(None, true).await;
            while session.busy() {
                session.update(None, true).await;
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(session.sources.len(), 1);
        assert!(session.sources[0].text.contains("winterstorm"));
    }
}
