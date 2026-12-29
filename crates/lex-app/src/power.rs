use std::{
    io,
    time::{Duration, Instant},
};
use windows::Win32::{
    Foundation::{CloseHandle, GetLastError, SetLastError, BOOLEAN, ERROR_SUCCESS, HANDLE, LUID},
    Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    },
    System::{
        Power::{GetPwrCapabilities, SetSuspendState, SYSTEM_POWER_CAPABILITIES},
        Shutdown::{ExitWindowsEx, EWX_POWEROFF, EWX_REBOOT, SHTDN_REASON_FLAG_PLANNED},
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

pub(crate) const DELAY: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Sleep,
    Hibernate,
    Shutdown,
    Restart,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Sleep => "Сон",
            Self::Hibernate => "Гибернация",
            Self::Shutdown => "Выключение",
            Self::Restart => "Перезагрузка",
        }
    }
}

#[derive(Clone)]
pub(crate) enum Action {
    Schedule(Kind),
    Cancel,
}

pub(crate) fn parse(text: &str) -> Option<Action> {
    let normalized = crate::custom_commands::key(text);
    let text = normalized
        .strip_prefix("пожалуйста ")
        .unwrap_or(&normalized);
    let text = text.strip_suffix(" пожалуйста").unwrap_or(text);
    use Kind::*;
    Some(Action::Schedule(match text {
        "усыпи компьютер"
        | "усыпи пк"
        | "переведи компьютер в сон"
        | "переведи пк в сон"
        | "переведи компьютер в спящий режим"
        | "переведи пк в спящий режим"
        | "sleep computer" => Sleep,
        "переведи компьютер в гибернацию"
        | "переведи пк в гибернацию"
        | "включи гибернацию"
        | "hibernate computer" => Hibernate,
        "выключи компьютер"
        | "выключи пк"
        | "выключи этот компьютер"
        | "shutdown computer"
        | "shut down computer" => Shutdown,
        "перезагрузи компьютер"
        | "перезагрузи пк"
        | "перезагрузи этот компьютер"
        | "restart computer" => Restart,
        "отмени выключение"
        | "отмени перезагрузку"
        | "отмени сон"
        | "отмени гибернацию"
        | "отмени питание"
        | "отмени действие питания"
        | "отмени команду питания"
        | "cancel shutdown"
        | "cancel restart" => return Some(Action::Cancel),
        _ => return None,
    }))
}

#[derive(Default)]
pub(crate) struct Countdown(Option<(Kind, Instant)>);

impl Countdown {
    pub fn pending(&self) -> bool {
        self.0.is_some()
    }

    pub fn schedule(&mut self, kind: Kind, now: Instant) -> io::Result<()> {
        if self.0.is_some() {
            return Err(io::Error::other(
                "Действие питания уже запланировано. Сначала отмените его.",
            ));
        }
        self.0 = Some((kind, now + DELAY));
        Ok(())
    }

    pub fn cancel(&mut self) -> bool {
        self.0.take().is_some()
    }

    pub fn cancel_status(&mut self, dispatched: bool) -> (&'static str, bool) {
        if self.cancel() {
            ("Действие питания отменено.", true)
        } else if dispatched {
            ("Запрос уже передан Windows.", false)
        } else {
            ("Нечего отменять.", false)
        }
    }

    pub fn status(&self, now: Instant) -> Option<String> {
        self.0.map(|(kind, deadline)| {
            let seconds = deadline
                .saturating_duration_since(now)
                .as_millis()
                .div_ceil(1000);
            if seconds > 0 {
                format!("{} через {seconds} с", kind.label())
            } else {
                format!(
                    "{} · ожидаю завершения ввода или текущей команды",
                    kind.label()
                )
            }
        })
    }

    pub fn take_due(&mut self, now: Instant, busy: bool) -> Option<Kind> {
        if !busy && self.0.is_some_and(|(_, deadline)| now >= deadline) {
            self.0.take().map(|(kind, _)| kind)
        } else {
            None
        }
    }
}

struct Privilege {
    token: HANDLE,
    previous: TOKEN_PRIVILEGES,
}

impl Privilege {
    fn acquire() -> io::Result<Self> {
        unsafe {
            let mut luid = LUID::default();
            LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut luid).map_err(io::Error::other)?;
            let mut token = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
            .map_err(io::Error::other)?;
            let mut privilege = Self {
                token,
                previous: TOKEN_PRIVILEGES::default(),
            };
            let requested = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let mut size = 0;
            SetLastError(ERROR_SUCCESS);
            AdjustTokenPrivileges(
                token,
                false,
                Some(&requested),
                std::mem::size_of::<TOKEN_PRIVILEGES>() as u32,
                Some(&mut privilege.previous),
                Some(&mut size),
            )
            .map_err(io::Error::other)?;
            let status = GetLastError();
            if status != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(status.0 as i32));
            }
            Ok(privilege)
        }
    }
}

impl Drop for Privilege {
    fn drop(&mut self) {
        unsafe {
            if self.previous.PrivilegeCount > 0 {
                let _ =
                    AdjustTokenPrivileges(self.token, false, Some(&self.previous), 0, None, None);
            }
            let _ = CloseHandle(self.token);
        }
    }
}

pub(crate) fn execute(kind: Kind, replay: bool) -> io::Result<()> {
    if matches!(kind, Kind::Sleep | Kind::Hibernate) {
        let mut capabilities = SYSTEM_POWER_CAPABILITIES::default();
        if !unsafe { GetPwrCapabilities(&mut capabilities) }.as_bool() {
            return Err(io::Error::other(
                "Windows не сообщила доступные режимы питания.",
            ));
        }
        if kind == Kind::Sleep
            && ![
                capabilities.SystemS1,
                capabilities.SystemS2,
                capabilities.SystemS3,
                capabilities.AoAc,
            ]
            .into_iter()
            .any(|supported| supported.as_bool())
        {
            return Err(io::Error::other("Сон недоступен на этом компьютере."));
        }
        if kind == Kind::Hibernate
            && !(capabilities.SystemS4.as_bool() && capabilities.HiberFilePresent.as_bool())
        {
            return Err(io::Error::other(
                "Гибернация недоступна или выключена в Windows.",
            ));
        }
    }
    let _privilege = Privilege::acquire()?;
    if replay {
        return Ok(());
    }
    unsafe {
        match kind {
            Kind::Shutdown => {
                ExitWindowsEx(EWX_POWEROFF, SHTDN_REASON_FLAG_PLANNED).map_err(io::Error::other)
            }
            Kind::Restart => {
                ExitWindowsEx(EWX_REBOOT, SHTDN_REASON_FLAG_PLANNED).map_err(io::Error::other)
            }
            Kind::Sleep | Kind::Hibernate => {
                if SetSuspendState(
                    BOOLEAN::from(kind == Kind::Hibernate),
                    BOOLEAN(0),
                    BOOLEAN(0),
                )
                .as_bool()
                {
                    Ok(())
                } else {
                    Err(io::Error::last_os_error())
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn deadline_waits_for_voice_and_cancellation_wins() {
        let now = Instant::now();
        let mut countdown = Countdown::default();
        countdown.schedule(Kind::Restart, now).unwrap();
        assert!(countdown.schedule(Kind::Sleep, now).is_err());
        assert_eq!(countdown.take_due(now + DELAY, true), None);
        assert!(countdown.cancel());
        assert_eq!(countdown.take_due(now + DELAY, false), None);
        countdown.schedule(Kind::Shutdown, now).unwrap();
        assert_eq!(
            countdown.take_due(now + DELAY - Duration::from_millis(1), false),
            None
        );
        assert_eq!(countdown.take_due(now + DELAY, false), Some(Kind::Shutdown));
        assert_eq!(countdown.take_due(now + DELAY, false), None);
    }

    #[test]
    fn accepts_literal_requests_and_leaves_questions_in_chat() {
        assert!(matches!(
            parse("Перезагрузи компьютер, пожалуйста."),
            Some(Action::Schedule(Kind::Restart))
        ));
        assert!(matches!(parse("Отмени гибернацию"), Some(Action::Cancel)));
        assert!(parse("Как выключить компьютер?").is_none());
        assert!(parse("Выключи звук").is_none());
    }
}
