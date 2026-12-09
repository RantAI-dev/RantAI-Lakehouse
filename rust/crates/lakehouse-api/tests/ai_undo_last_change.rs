//! `undo_last_change` before its confirm card (`AI-21` follow-up, plan ai-160).
//!
//! The undo is a `WriteLow` tool, so an unconfirmed call used to draft its
//! Confirm card before anything checked whether the undo could run. Now the
//! same checks the undo runs (the history walk included) run first, at both
//! dispatch sites: the chat loop and `POST /api/ai/tool`. A refusal is the
//! tool result with no card; a possible undo gets its card; the Confirm
//! restores as before; and the dry check writes nothing.
//!
//! The history is a `wiremock` stand-in for `ClickHouse`: `console.bi_board_version`
//! answers with the stamps the test sets, and every `INSERT` the stand-in gets
//! is a write. The chat turn's model is a `wiremock` stand-in too.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use common::{TestApp, create_assistant_principal, session_cookie_for_user, spin_up_with_env};
use lakehouse_store::dashboard_access::{NewRule, replace_item};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request as MockRequest, Respond, ResponseTemplate};

/// The start of the sentence the undo gives after someone else's change
/// (`SOMEONE_ELSE`).
const SOMEONE_ELSE: &str = "Someone changed this dashboard after the assistant";

/// The start of the sentence the undo gives with no assistant change left
/// (`NOTHING_TO_UNDO`).
const NOTHING_TO_UNDO: &str = "The assistant has no change to this dashboard to undo";

/// The history the stand-in `ClickHouse` answers with, newest first, as
/// `bi_board_version` rows.
type History = Arc<Mutex<Vec<Value>>>;

/// The stand-in `ClickHouse`: the version stamps the test sets, and every
/// other read empty.
struct Store {
    history: History,
}

impl Respond for Store {
    fn respond(&self, request: &MockRequest) -> ResponseTemplate {
        let sql = String::from_utf8_lossy(&request.body).into_owned();
        let rows = |data: Vec<Value>| {
            let n = data.len();
            ResponseTemplate::new(200).set_body_json(json!({ "meta": [], "data": data, "rows": n }))
        };
        if sql.starts_with("INSERT") || sql.starts_with("ALTER") || sql.starts_with("CREATE") {
            return ResponseTemplate::new(200).set_body_string("");
        }
        if sql.contains("SELECT is_deleted, owner_id, tenant_id FROM console.bi_board") {
            return rows(vec![json!({ "is_deleted": 0, "owner_id": "" })]);
        }
        // The full row the level check and the restore read: `b1`, live and unowned.
        if sql.contains("SELECT id, name, description") {
            return rows(vec![json!({
                "id": "b1", "name": "Board b1", "description": "", "created_by": "t",
                "layout_json": "", "filters_json": "", "public_token": "", "embed_enabled": "0",
                "folder_id": "", "created_at": "2026-10-10 00:00:00", "owner_id": "",
                "tabs_json": "", "embed_revoked_before": "0", "embed_revoked_jti_json": "[]",
                "embed_origins_json": "[]"
            })]);
        }
        if sql.contains("SELECT version, author_id, label FROM console.bi_board_version") {
            return rows(self.history.lock().unwrap().clone());
        }
        if sql.contains("SELECT state_json FROM console.bi_board_version") {
            let state = json!({ "v": 1, "name": "Board b1", "charts": [] });
            return rows(vec![json!({ "state_json": state.to_string() })]);
        }
        rows(vec![])
    }
}

/// One running app with its stand-ins and the history they answer with.
struct Fixture {
    app: TestApp,
    ch: MockServer,
    llm: MockServer,
    history: History,
}

async fn fixture() -> Fixture {
    let history: History = Arc::new(Mutex::new(Vec::new()));
    let ch = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(Store {
            history: Arc::clone(&history),
        })
        .mount(&ch)
        .await;
    let llm = MockServer::start().await;
    let overrides = HashMap::from([
        ("CH_URL".to_owned(), ch.uri()),
        ("LLM_URL".to_owned(), llm.uri()),
        ("LLM_API_KEY".to_owned(), "test-llm-key-not-real".to_owned()),
    ]);
    let app = spin_up_with_env(&overrides).await;
    Fixture {
        app,
        ch,
        llm,
        history,
    }
}

/// A `bi_board_version` row, as the stamp query returns it.
fn stamp(version: u32, author: Uuid, label: &str) -> Value {
    json!({ "version": version, "author_id": author.to_string(), "label": label })
}

/// A person who may write dashboards, with an `edit` rule on `b1` (the board
/// is unowned, so a rule is what lets them see and change it), and the session
/// cookie for them.
async fn writer(app: &TestApp) -> (Uuid, String) {
    let user = create_assistant_principal(&app.pool, "dashboard:read,dashboard:write").await;
    let edit = NewRule {
        user_id: Some(user),
        role_id: None,
        level: "edit".to_owned(),
    };
    replace_item(&app.pool, "board", "b1", &[edit], false, None)
        .await
        .unwrap();
    (user, session_cookie_for_user(&app.pool, user).await)
}

/// The other person in the history.
fn someone_else() -> Uuid {
    Uuid::from_u128(0x0a1b_2c3d_0000_0000_0000_0000_0000_0001)
}

/// The history after someone else's manual edit on top of the assistant's
/// change: the newest version is theirs, so the walk stops there.
fn after_a_manual_edit(me: Uuid) -> Vec<Value> {
    vec![
        stamp(2, someone_else(), ""),
        stamp(1, me, "Assistant: renamed the dashboard"),
    ]
}

/// The history after one assistant change with nothing on top of it.
fn after_an_assistant_change(me: Uuid) -> Vec<Value> {
    vec![
        stamp(2, me, "Assistant: renamed the dashboard"),
        stamp(1, someone_else(), ""),
    ]
}

/// One `POST /api/ai/tool` call in build mode.
async fn call(app: &TestApp, cookie: &str, tool: &str, args: Value) -> Value {
    let resp = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/tool")
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(
                    json!({ "tool": tool, "args": args, "mode": "build" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// The `INSERT` statements the stand-in `ClickHouse` got: every write.
async fn inserts(ch: &MockServer) -> Vec<String> {
    ch.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .filter(|sql| sql.starts_with("INSERT"))
        .collect()
}

/// After someone else's change on top of the assistant's, the unconfirmed
/// undo is refused at the route, the refusal is the tool result, nothing is
/// written, and no Confirm card is offered (`AI-21` follow-up).
#[tokio::test]
async fn an_unconfirmed_undo_after_a_manual_edit_is_refused_with_no_card_at_the_route() {
    let f = fixture().await;
    let (user, cookie) = writer(&f.app).await;
    *f.history.lock().unwrap() = after_a_manual_edit(user);

    let body = call(
        &f.app,
        &cookie,
        "undo_last_change",
        json!({ "board": "b1" }),
    )
    .await;

    assert_eq!(body["outcome"], "failed", "{body}");
    assert!(
        body["result"]["error"]
            .as_str()
            .is_some_and(|e| e.contains(SOMEONE_ELSE)),
        "{body}"
    );
    assert!(body["result"].get("needs_confirmation").is_none(), "{body}");
    assert!(
        inserts(&f.ch).await.is_empty(),
        "the dry check wrote a version"
    );
}

/// A board the assistant never changed has nothing to undo: the refusal
/// comes before the card, and nothing is written.
#[tokio::test]
async fn an_unconfirmed_undo_with_no_assistant_change_is_refused_with_no_card() {
    let f = fixture().await;
    let (_user, cookie) = writer(&f.app).await;

    let body = call(
        &f.app,
        &cookie,
        "undo_last_change",
        json!({ "board": "b1" }),
    )
    .await;

    assert_eq!(body["outcome"], "failed", "{body}");
    assert!(
        body["result"]["error"]
            .as_str()
            .is_some_and(|e| e.contains(NOTHING_TO_UNDO)),
        "{body}"
    );
    assert!(body["result"].get("needs_confirmation").is_none(), "{body}");
    assert!(
        inserts(&f.ch).await.is_empty(),
        "the dry check wrote a version"
    );
}

/// A board with only the requester's own manual edits has nothing to undo. The
/// refusal is the nothing sentence, not the "someone else" one (`AI-21`).
#[tokio::test]
async fn an_unconfirmed_undo_on_a_manual_only_board_says_nothing_to_undo() {
    let f = fixture().await;
    let (user, cookie) = writer(&f.app).await;
    *f.history.lock().unwrap() = vec![stamp(2, user, ""), stamp(1, user, "Created")];

    let body = call(
        &f.app,
        &cookie,
        "undo_last_change",
        json!({ "board": "b1" }),
    )
    .await;

    assert_eq!(body["outcome"], "failed", "{body}");
    assert!(
        body["result"]["error"]
            .as_str()
            .is_some_and(|e| e.contains(NOTHING_TO_UNDO)),
        "{body}"
    );
    assert!(body["result"].get("needs_confirmation").is_none(), "{body}");
    assert!(
        inserts(&f.ch).await.is_empty(),
        "the dry check wrote a version"
    );
}

/// After an assistant change that can be undone, the unconfirmed call still
/// draws its card and the dry check wrote nothing; the Confirm then restores
/// and labels the restore as it did before this fix.
#[tokio::test]
async fn an_unconfirmed_undo_after_an_assistant_change_draws_its_card_and_confirm_restores() {
    let f = fixture().await;
    let (user, cookie) = writer(&f.app).await;
    *f.history.lock().unwrap() = after_an_assistant_change(user);

    let card = call(
        &f.app,
        &cookie,
        "undo_last_change",
        json!({ "board": "b1" }),
    )
    .await;

    assert_eq!(card["outcome"], "needs_confirmation", "{card}");
    assert_eq!(card["result"]["needs_confirmation"], json!(true), "{card}");
    assert!(
        inserts(&f.ch).await.is_empty(),
        "the dry check before the card wrote a version"
    );

    let done = call(
        &f.app,
        &cookie,
        "undo_last_change",
        json!({ "board": "b1", "confirmed": true }),
    )
    .await;

    assert_eq!(done["outcome"], "executed", "{done}");
    let writes = inserts(&f.ch).await;
    assert!(
        writes
            .iter()
            .any(|sql| sql.contains("INSERT INTO console.bi_board_version")
                && sql.contains("Assistant undo of v2")),
        "the confirmed undo restores and labels the restore: {writes:?}"
    );
}

/// The card of another `WriteLow` tool is what it was before this fix: the
/// new check runs for the undo only.
#[tokio::test]
async fn another_write_low_tools_card_is_unchanged() {
    let f = fixture().await;
    let (_user, cookie) = writer(&f.app).await;

    let card = call(
        &f.app,
        &cookie,
        "rename_board",
        json!({ "id": "b1", "name": "Quarterly" }),
    )
    .await;

    assert_eq!(
        card,
        json!({
            "tool": "rename_board",
            "outcome": "needs_confirmation",
            "result": {
                "needs_confirmation": true,
                "tool": "rename_board",
                "args": { "id": "b1", "name": "Quarterly" },
                "summary": "Renames dashboard b1 to \"Quarterly\".",
            },
        }),
    );
}

/// One chat turn in build mode. The model's first round asks for
/// `undo_last_change` on `b1` and its second answers. Returns the tool results
/// the chat loop fed back to the model.
async fn chat_undo_results(f: &Fixture, cookie: &str) -> Vec<String> {
    let tool_round = json!({
        "choices": [{ "message": {
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_undo",
                "type": "function",
                "function": { "name": "undo_last_change", "arguments": "{\"board\":\"b1\"}" },
            }],
        } }],
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_round))
        .up_to_n_times(1)
        .mount(&f.llm)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{ "message": { "role": "assistant", "content": "Done." } }],
        })))
        .mount(&f.llm)
        .await;
    let resp = f
        .app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/ai/chat")
                .header("content-type", "application/json")
                .header("cookie", cookie)
                .body(Body::from(
                    json!({
                        "mode": "build",
                        "stream": false,
                        "messages": [{ "role": "user", "content": "Undo the assistant's last change to b1." }],
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    // The second model request carries the tool results the chat loop made.
    let requests = f.llm.received_requests().await.unwrap();
    let second = requests.get(1).expect("a second model round");
    let body: Value = serde_json::from_slice(&second.body).unwrap();
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The chat loop refuses an undo after someone else's change before any card:
/// the model reads the refusal as the tool result, and the result has no card.
#[tokio::test]
async fn an_undo_after_a_manual_edit_is_refused_in_the_chat_with_no_card() {
    let f = fixture().await;
    let (user, cookie) = writer(&f.app).await;
    *f.history.lock().unwrap() = after_a_manual_edit(user);

    let results = chat_undo_results(&f, &cookie).await;

    assert_eq!(results.len(), 1, "{results:?}");
    assert!(results[0].contains(SOMEONE_ELSE), "{results:?}");
    assert!(!results[0].contains("needs_confirmation"), "{results:?}");
}
