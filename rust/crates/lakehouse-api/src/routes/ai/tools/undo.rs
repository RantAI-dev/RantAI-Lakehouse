//! `undo_last_change` (`AI-21`): take a dashboard back to how it was before the
//! assistant's last change to it.
//!
//! The walk through the history is [`lakehouse_bi::versions::undo_target`]; the
//! write is the console's own revert, [`restore_version`], as the signed-in
//! person, so the edit check and every rule a revert checks run here too. The
//! restore is labelled `Assistant undo of v<n>`, so the next undo skips it and
//! goes one assistant change further back.
//!
//! Scope is board content only (charts, layout, filters, tabs, theme): a
//! version holds nothing else. Versions written before the assistant marked its
//! changes carry no marker and are refused, not guessed at.

use axum::response::IntoResponse;
use lakehouse_auth::Principal;
use lakehouse_bi::access::Level;
use lakehouse_bi::store::DEFAULT_BOARD_ID;
use lakehouse_bi::versions::{self, ASSISTANT_UNDO_PREFIX, NoUndo};
use lakehouse_core::ApiError;
use serde_json::{Map, Value, json};

use super::{api_result_to_value, response_to_value};
use crate::error::ApiResult;
use crate::json::ApiJson;
use crate::routes::dashboard_access::{require_board_level, require_can_ever, scope_for_write};
use crate::routes::dashboard_folders::classify_ch_error;
use crate::routes::dashboard_organise::{author_of, require_board, restore_version};
use crate::state::AppState;

/// The refusal when the newest change is not the assistant's to undo (`AI-21`
/// decision 2). The sentence after it says what the undo can reach.
const SOMEONE_ELSE: &str = "Someone changed this dashboard after the assistant; use Versions in the dashboard menu. Only changes the assistant made since it could undo them are undone here: changes made before the assistant could undo are not.";

/// The refusal when no kept version is left to undo.
const NOTHING_TO_UNDO: &str = "The assistant has no change to this dashboard to undo. Changes made before the assistant could undo are not undone here.";

/// The refusal when the assistant's change is the oldest kept version.
const NOTHING_EARLIER: &str = "The assistant's change is the oldest kept version, so there is no earlier version to go back to; use Versions in the dashboard menu.";

/// The refusal with no signed-in person attached.
const NO_PERSON: &str =
    "undo_last_change changes a dashboard as the signed-in person, and there is none.";

/// The request checks both paths run before any store is read: a signed-in
/// person, and a board that is named and is not the built-in one. A refusal is
/// the tool result, the same for the dry check and the undo (`AI-21`).
fn undo_request<'a>(
    principal: Option<&'a Principal>,
    args: &Map<String, Value>,
) -> Result<(&'a Principal, String), Value> {
    let Some(principal) = principal else {
        return Err(json!({ "error": NO_PERSON }));
    };
    let board = args
        .get("board")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if board.is_empty() {
        return Err(json!({ "error": "board is required" }));
    }
    if board == DEFAULT_BOARD_ID {
        return Err(json!({ "error": "The built-in dashboard keeps no history." }));
    }
    Ok((principal, board))
}

/// `undo_last_change`: revert the board to the version before the assistant's
/// newest change that has not been undone.
pub(super) async fn undo_last_change(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Value {
    let (principal, board) = match undo_request(principal, args) {
        Ok(request) => request,
        Err(refusal) => return refusal,
    };
    api_result_to_value(undo(state, principal, &board).await).await
}

/// `AI-21` follow-up: runs the undo's checks before its Confirm card is drafted,
/// so a refusal is the tool result and no card is offered. Nothing is written.
/// The Confirm runs the same checks again, because the history can change
/// between the card and the click.
///
/// # Errors
///
/// The tool-result JSON the model sees, with the sentence the undo would give.
pub(super) async fn check_before_confirm(
    state: &AppState,
    principal: Option<&Principal>,
    args: &Map<String, Value>,
) -> Result<(), Value> {
    let (principal, board) = undo_request(principal, args)?;
    match plan_undo(state, principal, &board).await {
        Ok(_) => Ok(()),
        Err(rejection) => Err(response_to_value(rejection.into_response()).await),
    }
}

/// The checks and the walk the undo runs, in the order the console runs them.
/// It writes nothing. The dry check before the card and the undo both call it.
/// Returns the version of the newest assistant change (`target`) and the
/// version it goes back to (`back`).
async fn plan_undo(state: &AppState, principal: &Principal, board: &str) -> ApiResult<(u32, u32)> {
    require_can_ever(state, principal, Level::Edit).await?;
    let scope = scope_for_write(state, principal).await?;
    let ch = &state.clickhouse;
    require_board(ch, board, &scope.viewer).await?;
    require_board_level(state, &scope, board, Level::Edit).await?;
    let stamps = versions::stamps(ch, board)
        .await
        .map_err(|err| classify_ch_error(&err))?;
    let author = author_of(principal);
    let target = match versions::undo_target(&stamps, &author.id) {
        Ok(target) => target,
        Err(NoUndo::NotTheAssistants) => {
            return Err(ApiError::Unprocessable(SOMEONE_ELSE.to_owned()).into());
        }
        Err(NoUndo::Nothing) => {
            return Err(ApiError::Unprocessable(NOTHING_TO_UNDO.to_owned()).into());
        }
    };
    let Some(back) = versions::version_before(&stamps, target) else {
        return Err(ApiError::Unprocessable(NOTHING_EARLIER.to_owned()).into());
    };
    Ok((target, back))
}

/// The checks, the walk and the restore, in the order the console runs them.
async fn undo(state: &AppState, principal: &Principal, board: &str) -> ApiResult<ApiJson<Value>> {
    let (target, back) = plan_undo(state, principal, board).await?;
    restore_version(
        state,
        principal,
        &axum::http::HeaderMap::new(),
        board,
        back,
        &format!("{ASSISTANT_UNDO_PREFIX}{target}"),
    )
    .await
}
