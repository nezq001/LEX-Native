//! Account actions handed off to the vendor's own CLI or application.
use super::Agent;
use std::{
    env, io,
    os::windows::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
const CHECK_TIMEOUT: Duration = Duration::from_secs(8);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
pub(crate) struct Account {
    pub guide: &'static str,
    pub help: &'static str,
    pub login: Option<&'static [&'static str]>,
    pub check: Option<&'static [&'static str]>,
}

impl Agent {
    pub(crate) fn account(self) -> Account {
        match self {
            Self::Codex => Account {
                guide: "Вход в ChatGPT через codex login. Подтвердите хуки LEX в /hooks или Settings → Hooks.",
                help: "https://developers.openai.com/codex/cli/reference#codex-login",
                login: Some(&["codex.exe", "login"]),
                check: Some(&["codex.exe", "login", "status"]),
            },
            Self::Claude => Account {
                guide: "Вход через claude auth login. После настройки хуков откройте новую сессию Claude Code.",
                help: "https://code.claude.com/docs/en/cli-reference#cli-commands",
                login: Some(&["claude.exe", "auth", "login"]),
                check: Some(&["claude.exe", "auth", "status"]),
            },
            Self::Gemini => Account {
                guide: "Откройте gemini и выберите вход в Google. Хуки начнут работать в новой сессии.",
                help: "https://geminicli.com/docs/get-started/authentication/",
                login: None,
                check: None,
            },
            Self::Cursor => Account {
                guide: "Вход в Cursor или через agent login в CLI. После настройки хуков откройте новую сессию.",
                help: "https://cursor.com/docs/cli/reference/authentication",
                login: Some(&["cursor-agent.exe", "login"]),
                check: None,
            },
            Self::Copilot => Account {
                guide: "Вход через copilot login или /login в CLI. После настройки хуков откройте новую сессию.",
                help: "https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/authenticate-copilot-cli",
                login: Some(&["copilot.exe", "login"]),
                check: None,
            },
            Self::OpenCode => Account {
                guide: "Выберите провайдера моделей через /connect или opencode auth login. Плагин LEX загрузится в новой сессии.",
                help: "https://opencode.ai/docs/cli/providers/",
                login: Some(&["opencode.exe", "auth", "login"]),
                check: None,
            },
            Self::Antigravity => Account {
                guide: "Войдите в Google через Antigravity. После настройки хуков откройте новую сессию.",
                help: "https://antigravity.google/docs/cli/install/",
                login: None,
                check: None,
            },
            Self::ClaudeDesktop => Account {
                guide: "Войдите в Claude Desktop. Для загрузки локального MCP-сервера LEX полностью перезапустите приложение.",
                help: "https://support.claude.com/en/articles/10949351-getting-started-with-local-mcp-servers-on-claude-desktop",
                login: None,
                check: None,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Unchecked,
    InClient,
    Checking,
    Waiting,
    Authorized,
    Unconfirmed,
    SignedOut,
    SignInAgain,
    CliMissing,
    TimedOut,
    Failed,
}

impl Status {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Unchecked => "Вход не проверен",
            Self::InClient => "Вход в клиенте",
            Self::Checking => "Проверяю вход…",
            Self::Waiting => "Ожидаю входа…",
            Self::Authorized => "Вход подтверждён CLI",
            Self::Unconfirmed => "Вход не подтверждён",
            Self::SignedOut => "Вход не выполнен",
            Self::SignInAgain => "Требуется повторный вход",
            Self::CliMissing => "CLI не найден",
            Self::TimedOut => "Время ожидания истекло",
            Self::Failed => "Ошибка проверки входа",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Check,
    Login,
}

pub(crate) fn run(account: Account, action: Action, previous: Status) -> Status {
    use Status::*;
    if let Action::Login = action {
        let Some(login) = account.login else {
            return InClient;
        };
        match run_cli(login, true) {
            Ok(0) if account.check.is_none() => return InClient,
            Ok(0) => {}
            Ok(_) => return Failed,
            Err(error) => return outcome(error),
        }
    }
    match account.check {
        Some(check) => match run_cli(check, false) {
            Ok(code) => check_status(code, check.first() == Some(&"claude.exe"), previous),
            Err(error) => outcome(error),
        },
        None => InClient,
    }
}

fn check_status(code: i32, signed_out_exit: bool, previous: Status) -> Status {
    match code {
        0 => Status::Authorized,
        // Codex also uses exit 1 for configuration and credential-store errors.
        1 if !signed_out_exit => Status::Unconfirmed,
        1 if matches!(previous, Status::Authorized | Status::SignInAgain) => Status::SignInAgain,
        1 => Status::SignedOut,
        _ => Status::Failed,
    }
}

fn outcome(error: io::Error) -> Status {
    match error.kind() {
        io::ErrorKind::NotFound => Status::CliMissing,
        io::ErrorKind::TimedOut => Status::TimedOut,
        _ => Status::Failed,
    }
}

fn find_cli(name: &str) -> io::Result<PathBuf> {
    let dirs = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&dirs)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Native CLI executable not found"))
}

fn run_cli(args: &[&str], interactive: bool) -> io::Result<i32> {
    let Some((name, arguments)) = args.split_first() else {
        return Err(io::Error::other("Missing CLI executable"));
    };
    let mut command = Command::new(find_cli(name)?);
    command.args(arguments).current_dir(env::temp_dir());
    let limit = if interactive {
        command.creation_flags(CREATE_NEW_CONSOLE);
        LOGIN_TIMEOUT
    } else {
        // Vendor status output can contain account or configuration metadata.
        command
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        CHECK_TIMEOUT
    };
    let mut child = command.spawn()?;
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status.code().unwrap_or(-1));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::from(io::ErrorKind::TimedOut));
        }
        thread::sleep(Duration::from_millis(80));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_status_requires_an_explicit_cli_success() {
        assert!(check_status(0, false, Status::Unchecked) == Status::Authorized);
        assert!(check_status(1, false, Status::Authorized) == Status::Unconfirmed);
        assert!(check_status(1, true, Status::Unchecked) == Status::SignedOut);
        assert!(check_status(1, true, Status::Authorized) == Status::SignInAgain);
        assert!(check_status(2, true, Status::Authorized) == Status::Failed);
        assert!(Agent::ClaudeDesktop.account().check.is_none());
        assert!(Agent::OpenCode.account().check.is_none());
    }
}
