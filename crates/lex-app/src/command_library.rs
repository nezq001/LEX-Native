use crate::{
    actions::Actions,
    commands_page::{Action, View},
    custom_commands::{Entry, Kind},
};
use std::io;

/// Edits the existing library through Actions; never owns a second copy.
pub(crate) struct Service {
    view: View,
}

impl Service {
    pub(crate) fn new(actions: &Actions, view: View) -> Self {
        view.entries(actions.custom.entries.clone(), None);
        view.status(
            actions.custom_error.as_ref().map_or_else(
                || "Создайте свою команду, псевдоним или сценарий.".into(),
                |error| format!("Файл команд повреждён: {error}"),
            ),
            false,
        );
        Self { view }
    }

    pub(crate) fn edit(
        &self,
        actions: &mut Actions,
        action: Action,
        running: bool,
    ) -> io::Result<()> {
        self.edit_with_import(actions, action, running, crate::legacy_commands::load)
    }

    fn edit_with_import(
        &self,
        actions: &mut Actions,
        action: Action,
        running: bool,
        load: impl FnOnce() -> io::Result<(Vec<Entry>, usize)>,
    ) -> io::Result<()> {
        if running {
            self.view.status(
                "Дождитесь окончания сценария, затем сохраните изменения.",
                true,
            );
            return Ok(());
        }
        let mut next = actions.custom.clone();
        let (selected, updated, status) = match action {
            Action::Save(revision, index, entry) if self.view.current(revision) => {
                let index = if let Some(i) = index {
                    let old = next
                        .entries
                        .get_mut(i)
                        .ok_or_else(|| io::Error::other("Запись не найдена."))?;
                    *old = entry.clone();
                    i
                } else {
                    next.entries.push(entry.clone());
                    next.entries.len() - 1
                };
                (Some(index), vec![entry], "Запись сохранена.".to_owned())
            }
            Action::Remove(revision, i)
                if self.view.current(revision) && i < next.entries.len() =>
            {
                next.entries.remove(i);
                (None, Vec::new(), "Запись удалена.".into())
            }
            Action::Import => {
                let (legacy, mut skipped) = load()?;
                let mut added = Vec::new();
                for entry in legacy {
                    let valid_alias = entry.kind != Kind::Alias || entry.target().is_ok();
                    next.entries.push(entry.clone());
                    if valid_alias && next.validate().is_ok() {
                        added.push(entry);
                    } else {
                        next.entries.pop();
                        skipped += 1;
                    }
                }
                (
                    None,
                    added.clone(),
                    format!("Импортировано: {}, пропущено: {skipped}.", added.len()),
                )
            }
            _ => return Err(io::Error::other("Запись не найдена.")),
        };
        actions.save_custom(next, &updated)?;
        self.view.entries(actions.custom.entries.clone(), selected);
        self.view.status(status, false);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{custom_commands::Kind, test_profile::TestProfile};

    fn entry(title: &str, phrase: &str) -> Entry {
        Entry {
            title: title.into(),
            phrases: phrase.into(),
            kind: Kind::Command,
            content: "заметка тестовая заметка".into(),
        }
    }

    #[test]
    fn edits_aliases_and_reopens_without_touching_other_profile_data() {
        let root = TestProfile::new();
        let settings = root.path().join("settings.json");
        std::fs::write(&settings, b"preserve settings").unwrap();
        let mut actions = Actions::open(root.path()).unwrap();
        let view = View::default();
        let service = Service::new(&actions, view.clone());
        assert!(view.current(1));
        let mut alias = entry("Браузер", "мой браузер");
        alias.kind = Kind::Alias;
        alias.content = std::env::current_exe().unwrap().to_string_lossy().into();
        service
            .edit(&mut actions, Action::Save(1, None, alias), false)
            .unwrap();
        assert!(actions.system_alias("мой браузер").is_some());
        assert!(view.current(2));
        service
            .edit(
                &mut actions,
                Action::Save(2, None, entry("Заметка", "моя заметка")),
                false,
            )
            .unwrap();
        service
            .edit(
                &mut actions,
                Action::Save(3, Some(1), entry("Изменено", "другая заметка")),
                false,
            )
            .unwrap();
        assert!(actions.custom.command("другая заметка").is_some());
        service
            .edit(&mut actions, Action::Remove(4, 1), false)
            .unwrap();
        assert_eq!(actions.custom.entries.len(), 1);
        drop(actions);
        let actions = Actions::open(root.path()).unwrap();
        assert!(actions.system_alias("мой браузер").is_some());
        assert_eq!(std::fs::read(settings).unwrap(), b"preserve settings");
    }

    #[test]
    fn stale_revision_and_busy_editor_do_not_commit() {
        let root = TestProfile::new();
        let mut actions = Actions::open(root.path()).unwrap();
        let view = View::default();
        let service = Service::new(&actions, view.clone());
        service
            .edit(
                &mut actions,
                Action::Save(1, None, entry("A", "команда а")),
                false,
            )
            .unwrap();
        let path = root.path().join("custom-commands.json");
        let before = std::fs::read(&path).unwrap();
        assert!(service
            .edit(&mut actions, Action::Remove(1, 0), false)
            .is_err());
        assert!(service
            .edit(
                &mut actions,
                Action::Save(1, Some(0), entry("B", "команда б")),
                false
            )
            .is_err());
        service
            .edit(&mut actions, Action::Remove(2, 0), true)
            .unwrap();
        service
            .edit_with_import(&mut actions, Action::Import, true, || {
                panic!("Busy editor must not read the legacy profile")
            })
            .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert_eq!(actions.custom.entries[0].title, "A");
        assert!(view.current(2));
    }

    #[test]
    fn failed_write_and_invalid_alias_preserve_memory_and_revision() {
        let root = TestProfile::new();
        let mut actions = Actions::open(root.path()).unwrap();
        let view = View::default();
        let service = Service::new(&actions, view.clone());
        let mut alias = entry("Missing", "нет приложения");
        alias.kind = Kind::Alias;
        alias.content = "lex_nonexistent_application_qa".into();
        assert!(service
            .edit(&mut actions, Action::Save(1, None, alias), false)
            .is_err());
        let path = root.path().join("custom-commands.json");
        std::fs::create_dir(&path).unwrap();
        assert!(service
            .edit(
                &mut actions,
                Action::Save(1, None, entry("A", "команда а")),
                false
            )
            .is_err());
        assert!(actions.custom.entries.is_empty());
        assert!(view.current(1));
        assert!(path.is_dir());
    }

    #[test]
    fn import_skips_conflicts_and_preserves_loader_error_without_global_profile() {
        let root = TestProfile::new();
        let mut actions = Actions::open(root.path()).unwrap();
        let view = View::default();
        let service = Service::new(&actions, view.clone());
        let first = entry("A", "команда а");
        service
            .edit(&mut actions, Action::Save(1, None, first.clone()), false)
            .unwrap();
        service
            .edit_with_import(&mut actions, Action::Import, false, || {
                Ok((vec![first, entry("B", "команда б")], 1))
            })
            .unwrap();
        assert_eq!(actions.custom.entries.len(), 2);
        let path = root.path().join("custom-commands.json");
        let before = std::fs::read(&path).unwrap();
        assert!(service
            .edit_with_import(&mut actions, Action::Import, false, || Err(
                io::Error::other("import failed")
            ))
            .is_err());
        assert_eq!(std::fs::read(path).unwrap(), before);
        assert!(view.current(3));
    }

    #[test]
    fn corrupted_library_is_not_overwritten() {
        let root = TestProfile::new();
        let path = root.path().join("custom-commands.json");
        std::fs::write(&path, b"broken").unwrap();
        let mut actions = Actions::open(root.path()).unwrap();
        let view = View::default();
        let service = Service::new(&actions, view.clone());
        assert!(service
            .edit(
                &mut actions,
                Action::Save(1, None, entry("A", "команда а")),
                false
            )
            .is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"broken");
        assert!(view.current(1));
    }
}
