use lex_core::{
    commands::{Call, Catalog, CommandContext, CommandError},
    journal::{Evidence, Journal, JournalError, Receipt, State},
};
use lex_windows::WindowInfo;
use serde::{Deserialize, Serialize};
use std::{
    error::Error,
    io::{self, BufRead, Read, Write},
    path::Path,
    process::Child,
    time::Instant,
};

/// Trusted local CLI envelope. Model-generated arguments are only deserialized
/// as Call. Confirmation comes from the caller, outside the tool payload.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    call: Call,
    #[serde(default)]
    confirm_close: bool,
}

#[derive(Serialize)]
pub(crate) struct Response {
    pub receipt: Receipt,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows: Option<Vec<WindowInfo>>,
}

struct Outcome {
    evidence: Evidence,
    summary: String,
    windows: Option<Vec<WindowInfo>>,
}

pub(crate) struct Session {
    catalog: Catalog,
    journal: Journal,
    context: CommandContext,
    launched: Option<Child>,
}

impl Session {
    pub fn open(catalog: Catalog, directory: &Path) -> Result<Self, JournalError> {
        Ok(Self {
            catalog,
            journal: Journal::open(directory)?,
            context: CommandContext::default(),
            launched: None,
        })
    }

    pub fn catalog(&mut self, catalog: Catalog) {
        self.catalog = catalog;
    }

    pub(crate) fn steam_context(&self) -> Option<std::path::PathBuf> {
        self.context
            .recent_executable(crate::steam::CONTEXT_ID, Instant::now())
            .map(Path::to_owned)
    }

    pub(crate) fn steam_finished(&mut self, result: &crate::steam::Outcome) {
        match result {
            crate::steam::Outcome::Opened { executable, .. } => {
                self.context.remember(
                    crate::steam::CONTEXT_ID.into(),
                    executable.clone(),
                    Instant::now(),
                );
            }
            crate::steam::Outcome::Closed { executable, .. } => {
                if self.steam_context().as_ref() == Some(executable) {
                    self.context.clear();
                }
            }
        }
    }

    pub(crate) fn clear_open_context(&mut self) {
        self.context.clear();
        self.launched = None;
    }

    pub fn voice(&mut self, call: Call) -> Result<Response, JournalError> {
        self.execute(Request {
            call,
            confirm_close: true,
        })
    }

    fn execute(&mut self, request: Request) -> Result<Response, JournalError> {
        let call = request.call;
        let explicit_id = match &call {
            Call::OpenApp(args) => Some(args.app_id.clone()),
            Call::CloseApp(args) => args.app_id.clone(),
            Call::WindowsList(_) => None,
        };
        if matches!(call, Call::OpenApp(_)) {
            self.clear_open_context();
        }
        let id = self.journal.begin(call.tool(), explicit_id.clone())?;
        if call.descriptor().confirmation_required && !request.confirm_close {
            let receipt = self.journal.finish(
                id,
                State::Cancelled,
                Evidence::NotStarted,
                "close requires confirmation from the operator".to_owned(),
            )?;
            return Ok(Response {
                receipt,
                windows: None,
            });
        }
        let target = match &call {
            Call::OpenApp(args) => self.catalog.resolve(&args.app_id).map(Some),
            Call::CloseApp(args) => self
                .context
                .close_target(args.app_id.as_deref(), &self.catalog, Instant::now())
                .map(Some),
            Call::WindowsList(_) => Ok(None),
        };
        let app_id = target
            .as_ref()
            .ok()
            .and_then(|item| item.as_ref())
            .map(|(app, _)| app.id.clone())
            .or(explicit_id);
        self.journal.start(id, app_id)?;
        let outcome = target.and_then(|target| match (&call, target) {
            (Call::WindowsList(_), None) => {
                let windows = lex_windows::windows()?;
                Ok(Outcome {
                    evidence: Evidence::Observed,
                    summary: format!("{} visible windows", windows.len()),
                    windows: Some(windows),
                })
            }
            (Call::OpenApp(_), Some((app, executable))) => {
                let child = lex_windows::launch_child_in(
                    &executable,
                    &app.args,
                    app.working_directory.as_deref(),
                )?;
                let pid = child.id();
                self.launched = Some(child);
                self.context
                    .remember(app.id.clone(), executable, Instant::now());
                Ok(Outcome {
                    evidence: Evidence::DispatchAccepted,
                    summary: format!("process created (PID {pid})"),
                    windows: None,
                })
            }
            (Call::CloseApp(args), Some((_, executable))) => {
                let result = if args.app_id.is_none() {
                    let child = self.launched.as_mut().ok_or(CommandError::MissingContext)?;
                    lex_windows::request_close_launched(&executable, child)?
                } else {
                    lex_windows::request_close(&executable)?
                };
                if result.posted == 0 {
                    return Err(io::Error::other(
                        "no matching visible window accepted the close request",
                    )
                    .into());
                }
                self.context.clear();
                self.launched = None;
                Ok(Outcome {
                    evidence: Evidence::CloseRequestSent,
                    summary: format!(
                        "close requested for {} windows; {} rejected",
                        result.posted, result.rejected
                    ),
                    windows: None,
                })
            }
            _ => unreachable!("target is resolved by the same call"),
        });
        match outcome {
            Ok(result) => Ok(Response {
                receipt: self.journal.finish(
                    id,
                    State::Completed,
                    result.evidence,
                    result.summary,
                )?,
                windows: result.windows,
            }),
            Err(error) => Ok(Response {
                receipt: self.journal.finish(
                    id,
                    State::Failed,
                    Evidence::Error,
                    error.to_string(),
                )?,
                windows: None,
            }),
        }
    }
}

pub fn run(catalog: &Path, directory: &Path) -> Result<(), Box<dyn Error>> {
    let mut session = Session::open(Catalog::load(catalog)?, directory)?;
    const MAX_REQUEST_BYTES: usize = 8192;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let bytes = (&mut input)
            .take((MAX_REQUEST_BYTES + 2) as u64)
            .read_until(b'\n', &mut line)?;
        if bytes == 0 {
            return Ok(());
        }
        if bytes == MAX_REQUEST_BYTES + 2 && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
        }
        let payload = line.strip_suffix(b"\n").unwrap_or(&line);
        let payload = payload.strip_suffix(b"\r").unwrap_or(payload);
        let request = if payload.len() <= MAX_REQUEST_BYTES {
            serde_json::from_slice::<Request>(payload).map_err(CommandError::from)
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidInput, "tool request exceeds 8 KiB").into())
        };
        match request {
            Ok(request) => serde_json::to_writer(&mut output, &session.execute(request)?)?,
            Err(error) => serde_json::to_writer(
                &mut output,
                &serde_json::json!({"error": error.to_string()}),
            )?,
        }
        output.write_all(b"\n")?;
        output.flush()?;
    }
}
