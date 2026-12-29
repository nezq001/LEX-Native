//! Runtime user settings and preference persistence; UI and device effects stay outside.
use crate::{input_settings, profile};
use lex_core::config::PerformanceMode;
use std::{
    io,
    path::{Path, PathBuf},
};

pub(crate) struct Service {
    root: PathBuf,
    general: profile::Settings,
    input: input_settings::Settings,
}

impl Service {
    pub(crate) fn open(root: PathBuf) -> io::Result<Self> {
        let general = profile::Settings::load(&root)?;
        Ok(Self {
            root,
            general,
            input: input_settings::Settings::default(),
        })
    }
    pub(crate) fn root(&self) -> &Path {
        &self.root
    }
    pub(crate) fn general(&self) -> profile::Settings {
        self.general
    }
    pub(crate) fn input(&self) -> &input_settings::Settings {
        &self.input
    }
    // Keep nonfatal input fallback at the original Models startup phase.
    pub(crate) fn load_input(&mut self) -> io::Result<()> {
        match read_input(&self.root) {
            Ok(input) => {
                self.input = input;
                Ok(())
            }
            Err(error) => {
                self.input = input_settings::Settings::default();
                Err(error)
            }
        }
    }
    pub(crate) fn set_mode(&mut self, mode: PerformanceMode) {
        self.general.performance_mode = mode;
    }
    pub(crate) fn set_tts(&mut self, enabled: bool) {
        self.general.tts_enabled = enabled;
    }
    pub(crate) fn set_wake(&mut self, enabled: bool) {
        self.general.wake_enabled = enabled;
    }
    pub(crate) fn set_visualizer(&mut self, enabled: bool) {
        self.general.audio_visualizer = enabled;
    }
    // General settings intentionally change memory before save, as before.
    pub(crate) fn save_general(&self) -> io::Result<()> {
        self.general.save(&self.root)
    }
    pub(crate) fn update_input(&mut self, input: input_settings::Settings) -> io::Result<Vec<i32>> {
        let keys = input_settings::parse_hotkey(&input.hotkey)?;
        profile::write(&self.root.join("input-settings.json"), &input)?;
        self.input = input;
        Ok(keys)
    }
    pub(crate) fn palette_conflicts_input(&self, shortcut: &str) -> bool {
        let current = input_settings::palette_chord(&self.input.hotkey).ok();
        current.is_some() && input_settings::palette_chord(shortcut).ok() == current
    }
    pub(crate) fn input_conflicts_palette(&self, input: &input_settings::Settings) -> bool {
        let palette = input_settings::palette_chord(&palette_shortcut(&self.root)).ok();
        palette.is_some() && input_settings::palette_chord(&input.hotkey).ok() == palette
    }
}

pub(crate) fn read_input(root: &Path) -> io::Result<input_settings::Settings> {
    let settings: input_settings::Settings = profile::read(&root.join("input-settings.json"))?;
    input_settings::parse_hotkey(&settings.hotkey)?;
    Ok(settings)
}
pub(crate) fn palette_shortcut(root: &Path) -> String {
    profile::read::<Option<String>>(&root.join("palette-shortcut.json"))
        .ok()
        .flatten()
        .unwrap_or_else(|| input_settings::PALETTE_DEFAULT.into())
}
// Called after successful native hotkey registration; rollback stays in tray.
pub(crate) fn save_palette(root: &Path, shortcut: &str) -> io::Result<()> {
    profile::write(&root.join("palette-shortcut.json"), &shortcut)
}
#[cfg(test)]
fn sidebar_collapsed(path: &Path) -> bool {
    profile::read(path).unwrap_or_default()
}
#[cfg(test)]
fn save_sidebar(path: &Path, collapsed: bool) -> io::Result<()> {
    profile::write(path, &collapsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_profile::TestProfile;
    fn input(key: &str) -> input_settings::Settings {
        input_settings::Settings {
            microphone: Some("USB Микрофон".into()),
            hotkey: key.into(),
            ..Default::default()
        }
    }

    #[test]
    fn missing_settings_use_defaults_without_writing_files() {
        let profile = TestProfile::new();
        let mut service = Service::open(profile.path().to_owned()).unwrap();
        service.load_input().unwrap();
        assert!(service.general().wake_enabled && !service.general().tts_enabled);
        assert_eq!(service.input().hotkey, "Right Alt");
        assert_eq!(service.root(), profile.path());
        assert!(!profile.path().join("settings.json").exists());
        assert!(!profile.path().join("input-settings.json").exists());
    }
    #[test]
    fn changes_survive_reopen_without_touching_other_profile_data() {
        let profile = TestProfile::new();
        let archive = profile.path().join("conversations.json");
        std::fs::write(&archive, b"existing conversations").unwrap();
        let mut service = Service::open(profile.path().to_owned()).unwrap();
        service.set_mode(PerformanceMode::Eco);
        service.set_tts(true);
        service.set_wake(false);
        service.set_visualizer(false);
        service.save_general().unwrap();
        let mut selected = input("Right Ctrl");
        selected.capsule_display = r"\\.\DISPLAY2".into();
        service.update_input(selected).unwrap();
        let mut restored = Service::open(profile.path().to_owned()).unwrap();
        restored.load_input().unwrap();
        assert!(
            restored.general().tts_enabled
                && !restored.general().wake_enabled
                && !restored.general().audio_visualizer
        );
        assert!(matches!(
            restored.general().performance_mode,
            PerformanceMode::Eco
        ));
        assert_eq!(restored.input().hotkey, "Right Ctrl");
        assert_eq!(restored.input().capsule_display, r"\\.\DISPLAY2");
        assert_eq!(restored.input().microphone.as_deref(), Some("USB Микрофон"));
        assert_eq!(std::fs::read(archive).unwrap(), b"existing conversations");
    }
    #[test]
    fn reads_input_settings_from_profiles_with_old_narrator_option() {
        let profile = TestProfile::new();
        let path = profile.path().join("input-settings.json");
        std::fs::write(
            &path,
            r#"{"microphone":"USB Микрофон","hotkey":"Right Ctrl","announce_sections":true}"#,
        )
        .unwrap();
        let mut service = Service::open(profile.path().to_owned()).unwrap();
        service.load_input().unwrap();
        assert_eq!(service.input().hotkey, "Right Ctrl");
        assert_eq!(service.input().microphone.as_deref(), Some("USB Микрофон"));
        service.update_input(service.input().clone()).unwrap();
        assert!(!std::fs::read_to_string(path)
            .unwrap()
            .contains("announce_sections"));
    }
    #[test]
    fn damaged_files_are_not_replaced_by_defaults() {
        let profile = TestProfile::new();
        let path = profile.path().join("input-settings.json");
        std::fs::write(&path, b"{bad").unwrap();
        let mut service = Service::open(profile.path().to_owned()).unwrap();
        assert!(service.load_input().is_err());
        assert_eq!(service.input().hotkey, "Right Alt");
        assert_eq!(std::fs::read(&path).unwrap(), b"{bad");
        let general = profile.path().join("settings.json");
        std::fs::write(&general, b"{bad").unwrap();
        assert!(Service::open(profile.path().to_owned()).is_err());
        assert_eq!(std::fs::read(general).unwrap(), b"{bad");
    }
    #[test]
    fn invalid_or_unsaved_input_does_not_replace_active_input() {
        let profile = TestProfile::new();
        let mut service = Service::open(profile.path().to_owned()).unwrap();
        assert!(service.update_input(input("not-a-key")).is_err());
        assert!(!profile.path().join("input-settings.json").exists());
        std::fs::create_dir(profile.path().join("input-settings.json")).unwrap();
        assert!(service.update_input(input("F8")).is_err());
        assert_eq!(service.input().hotkey, "Right Alt");
    }
    #[test]
    fn palette_conflicts_are_checked_both_ways_using_saved_preference() {
        let profile = TestProfile::new();
        let mut service = Service::open(profile.path().to_owned()).unwrap();
        assert!(service.input_conflicts_palette(&input("Ctrl+Space")));
        service.update_input(input("Ctrl+Shift+Space")).unwrap();
        assert!(service.palette_conflicts_input("Ctrl+Shift+Space"));
        assert!(!service.palette_conflicts_input("Alt+Shift+Space"));
        save_palette(service.root(), "Alt+Shift+Space").unwrap();
        assert_eq!(palette_shortcut(service.root()), "Alt+Shift+Space");
        assert!(!service.input_conflicts_palette(&input("Ctrl+Space")));
    }
    #[test]
    fn sidebar_and_palette_keep_fallback_and_json_schema() {
        let profile = TestProfile::new();
        let path = profile.path().join("sidebar-collapsed.json");
        std::fs::write(&path, b"broken").unwrap();
        assert!(!sidebar_collapsed(&path));
        assert_eq!(std::fs::read(&path).unwrap(), b"broken");
        save_sidebar(&path, true).unwrap();
        assert!(sidebar_collapsed(&path));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(path).unwrap()).unwrap(),
            true
        );
        std::fs::write(profile.path().join("palette-shortcut.json"), b"123").unwrap();
        assert_eq!(
            palette_shortcut(profile.path()),
            input_settings::PALETTE_DEFAULT
        );
    }
    #[test]
    fn profiles_are_isolated_and_general_save_failure_preserves_memory_semantics() {
        let first = TestProfile::new();
        let second = TestProfile::new();
        let mut service = Service::open(first.path().to_owned()).unwrap();
        service.set_tts(true);
        service.save_general().unwrap();
        assert!(
            !Service::open(second.path().to_owned())
                .unwrap()
                .general()
                .tts_enabled
        );
        std::fs::remove_file(first.path().join("settings.json")).unwrap();
        std::fs::create_dir(first.path().join("settings.json")).unwrap();
        service.set_wake(false);
        assert!(service.save_general().is_err());
        assert!(!service.general().wake_enabled);
    }

    #[test]
    #[ignore = "requires native Windows hotkey registration and file sharing semantics"]
    fn windows_user_profile_hotkey_reopen_and_locked_file() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::{
            Foundation::HWND,
            UI::Input::KeyboardAndMouse::{
                RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_NOREPEAT,
            },
        };
        struct Registration(i32);
        impl Drop for Registration {
            fn drop(&mut self) {
                let _ = unsafe { UnregisterHotKey(HWND(0), self.0) };
            }
        }
        let profile = TestProfile::new();
        let mut service = Service::open(profile.path().to_owned())?;
        service.load_input()?;
        service.update_input(input("Right Ctrl"))?;
        let path = service.root().join("input-settings.json");
        let before = std::fs::read(&path)?;
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)?;
        assert!(service.update_input(input("F8")).is_err());
        assert_eq!(service.input().hotkey, "Right Ctrl");
        drop(locked);
        assert_eq!(std::fs::read(&path)?, before);
        assert!(std::fs::read_dir(service.root())?.all(|entry| entry
            .unwrap()
            .path()
            .extension()
            .is_none_or(|extension| extension != "tmp")));
        let shortcut = "Ctrl+Shift+F23";
        let chord = input_settings::palette_chord(shortcut)?;
        unsafe {
            RegisterHotKey(
                HWND(0),
                0x6e01,
                HOT_KEY_MODIFIERS(chord.0) | MOD_NOREPEAT,
                chord.1,
            )
        }
        .map_err(io::Error::other)?;
        let _registered = Registration(0x6e01);
        save_palette(service.root(), shortcut)?;
        save_sidebar(&service.root().join("sidebar-collapsed.json"), true)?;
        service.set_mode(PerformanceMode::Balanced);
        service.set_tts(false);
        service.save_general()?;
        drop(service);
        let mut reopened = Service::open(profile.path().to_owned())?;
        reopened.load_input()?;
        assert_eq!(reopened.input().hotkey, "Right Ctrl");
        assert!(!reopened.general().tts_enabled);
        assert_eq!(palette_shortcut(reopened.root()), shortcut);
        assert!(sidebar_collapsed(
            &reopened.root().join("sidebar-collapsed.json")
        ));
        assert!(reopened.input_conflicts_palette(&input(shortcut)));
        crate::voice::emit(&serde_json::json!({"event":"user_profile_verified","hotkey_registered":true,"locked_save_preserved":true,
            "reopened":true,"sidebar_preserved":true,"profile_isolated":true})).map_err(|error| io::Error::other(error.to_string()))
    }
}
