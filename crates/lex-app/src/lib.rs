#![deny(unsafe_op_in_unsafe_fn)]

pub mod actions;
mod app_catalog;
mod app_discovery;
mod button_motion;
mod clipboard;
mod clipboard_page;
mod command_library;
mod commands_page;
mod cues;
mod custom_commands;
mod dark_menu;
pub mod desktop;
mod diagnostics;
pub mod dialogue;
mod dialogue_context;
mod display_wmi;
mod document_session;
mod document_window;
mod documents;
mod documents_page;
mod explorer_control;
mod file_control;
mod file_intents;
mod game_context;
mod performance;
mod popup_motion;
mod power;
mod power_service;
pub mod profile;
mod recycle_bin;
mod request_execution;
mod request_router;
mod selection;
pub mod session;
mod spoken_numbers;
mod steam;
mod system_control;
mod system_intents;
mod tray;
mod tts_service;
mod typography;
mod ui_theme;
mod update_service;
pub mod updates;
mod user_profile;
pub mod voice;
mod voice_input;
mod wake;

pub const VERSION: &str = match option_env!("LEX_NATIVE_BUILD_VERSION") {
    Some(version) => version,
    None => "0.9.75",
};
mod agent_setup;
mod cursor;
pub mod hub;
mod input_settings;
mod installed_apps;
mod legacy_chats;
mod legacy_commands;
mod local_models;
mod model_packs;
mod model_packs_window;
mod music_artwork;
mod native_ocr;
mod native_view;
mod notification_service;
mod palette;
pub mod perception;
mod scenario_service;
mod screen_accessibility;
mod screen_capture;
mod screen_service;
mod web_http;
mod web_media;
pub mod web_search;
mod web_session;
mod workspace;
mod workspace_navigation;

#[cfg(test)]
mod test_profile;
