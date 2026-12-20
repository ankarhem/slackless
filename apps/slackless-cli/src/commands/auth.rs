use std::process::ExitCode;

use anyhow::{Context, Result};
use slackless_core::auth::{Session, SessionStore};

use crate::{Ctx, fail, output, session};

pub(crate) fn cmd_auth_status(ctx: &Ctx) -> Result<ExitCode> {
    let sessions = match ctx.try_sessions() {
        Ok(sessions) => sessions,
        Err(err) => return Ok(fail(ctx, "session_store_error", &err)),
    };
    emit_auth_status(ctx, sessions)
}

fn emit_auth_status(ctx: &Ctx, sessions: &[Session]) -> Result<ExitCode> {
    let entries = session::status_entries(sessions);
    let view = output::AuthStatusView {
        signed_in: entries.iter().any(|entry| entry.has_secrets),
        workspaces: entries
            .iter()
            .map(output::WorkspaceView::from_entry)
            .collect(),
    };
    output::emit(ctx.json, &view, &output::auth_human(&view));
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn cmd_auth_login(ctx: &Ctx, workspace_domain: Option<String>) -> Result<ExitCode> {
    let sessions =
        slackless_auth::embedded_sign_in(slackless_auth::SignInRequest { workspace_domain })
            .context("signing in")?;
    let store = SessionStore::new()?;
    for session in sessions {
        store.upsert(session)?;
    }
    emit_auth_status(ctx, &store.load()?)
}

pub(crate) fn cmd_auth_logout(ctx: &Ctx, workspace: Option<&str>) -> Result<ExitCode> {
    let store = SessionStore::new()?;
    for session in store.load()? {
        if workspace.is_none_or(|team| team == session.team_id.as_str()) {
            store.remove(&session.team_id)?;
        }
    }
    emit_auth_status(ctx, &store.load()?)
}
