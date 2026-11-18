//! §spec agente-nas-abas-do-dono
//!
//! Binding an owner browser tab to a conversation or a tree, so the agent can act in that tab.
//!
//! # Contract with the daemon (the sibling `core-lease` branch must match it)
//!
//! Both calls go to the daemon at `http://127.0.0.1:8791` with `Authorization: Bearer <token>`:
//!
//! ```text
//! POST   /browser/embedded/tabs/{tab}/bind
//!        body: {"conversation_id": "<id>" | "tree_id": "<id>",   // exactly one of the two
//!               "target_id": "<CDP Target.targetId of the tab>",
//!               "url": "<the tab's current url>"}
//! DELETE /browser/embedded/tabs/{tab}/bind
//!        (no body)
//! ```
//!
//! `{tab}` is the shell's tab id (`[A-Za-z0-9_-]{1,64}`). A non-2xx reply is returned to the caller
//! as `daemon_<status>: <body>`. The route and field names live in the constants and in
//! [`BindBody`] below and nowhere else.
//!
//! # Scope rule (spec §2)
//!
//! A tab of scope X can only be bound to X; a tab with no project can be bound to any project.
//! Only owner tabs are bindable. [`check_bind_scope`] is the pure rule, the commands apply it.
//!
//! # The risky WebView2 calls
//!
//! [`get_target_id`] is the one place `CoreWebView2.CallDevToolsProtocolMethod("Target.getTargetInfo")`
//! is called, and [`parse_target_id`] the one place its reply is read. If the phase-0 spike shows
//! the call does not work on a child webview, only those two change.

use std::time::Duration;

use serde::Serialize;
use tauri::AppHandle;

use crate::browser::{check_tab_id, owner_cdp_of, tab_scope, Role};

/// The daemon's HTTP origin (the same one `transport.ts` uses).
const DAEMON_URL: &str = "http://127.0.0.1:8791";
/// Path of the bind route; `{tab}` is replaced by the tab id.
const BIND_ROUTE: &str = "/browser/embedded/tabs/{tab}/bind";
/// How long to wait for the CDP reply and for the daemon.
const TIMEOUT: Duration = Duration::from_secs(5);

/// The JSON body of `POST` bind. `None` fields are omitted, so exactly one of `conversation_id` and
/// `tree_id` is sent.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct BindBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree_id: Option<String>,
    target_id: String,
    url: String,
}

/// The bind route of `tab`. The tab id is validated by the caller (it is path-safe).
fn bind_path(tab: &str) -> String {
    BIND_ROUTE.replace("{tab}", tab)
}

/// Exactly one of the conversation and the tree must be given, and non-empty.
fn check_subject(conversation_id: Option<&str>, tree_id: Option<&str>) -> Result<(), String> {
    let given = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
    match (given(conversation_id), given(tree_id)) {
        (true, false) | (false, true) => Ok(()),
        _ => Err("bind_subject_invalid".to_string()),
    }
}

/// Whether a tab of scope `tab_project` (`None` = no project) with `tab_role` may be bound to a
/// conversation or tree of `target_project` (`None` = the target has no project).
///
/// - only an owner tab is bindable (`bind_not_owner_tab`);
/// - a tab with no project binds to anything;
/// - a tab of project X binds only to X (`bind_scope_mismatch`).
pub(crate) fn check_bind_scope(
    tab_project: Option<&str>,
    tab_role: Role,
    target_project: Option<&str>,
) -> Result<(), String> {
    if tab_role != Role::Owner {
        return Err("bind_not_owner_tab".to_string());
    }
    match tab_project {
        None => Ok(()),
        Some(x) if target_project == Some(x) => Ok(()),
        Some(_) => Err("bind_scope_mismatch".to_string()),
    }
}

/// `targetInfo.targetId` of a `Target.getTargetInfo` reply.
fn parse_target_id(reply: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(reply).map_err(|_| "target_info_invalid".to_string())?;
    value
        .pointer("/targetInfo/targetId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "target_info_invalid".to_string())
}

/// The CDP `Target.targetId` of the tab's page, from `CoreWebView2.CallDevToolsProtocolMethod`.
/// Isolated on purpose (spec phase 0 b): the one function that changes if the spike fails.
#[cfg(windows)]
async fn get_target_id(app: &AppHandle, tab_id: &str) -> Result<String, String> {
    use webview2_com::{CallDevToolsProtocolMethodCompletedHandler, CoTaskMemPWSTR};

    let webview = crate::browser::webview_of(app, tab_id)?;
    let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
    webview
        .with_webview(move |platform| {
            // SAFETY: COM calls on the controller wry created, on the thread that owns it. The
            // handler is reference-counted by COM and dropped after it fires.
            unsafe {
                let core = match platform.controller().CoreWebView2() {
                    Ok(core) => core,
                    Err(e) => {
                        let _ = tx.send(Err(format!("target_info_failed: {e}")));
                        return;
                    }
                };
                let tx_done = tx.clone();
                let handler = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(
                    move |status, json| {
                        let _ = tx_done.send(match status {
                            Ok(()) => Ok(json),
                            Err(e) => Err(format!("target_info_failed: {e}")),
                        });
                        Ok(())
                    },
                ));
                let method = CoTaskMemPWSTR::from("Target.getTargetInfo");
                let params = CoTaskMemPWSTR::from("{}");
                if let Err(e) = core.CallDevToolsProtocolMethod(
                    *method.as_ref().as_pcwstr(),
                    *params.as_ref().as_pcwstr(),
                    &handler,
                ) {
                    let _ = tx.send(Err(format!("target_info_failed: {e}")));
                }
            }
        })
        .map_err(|e| format!("target_info_failed: {e}"))?;
    let reply = tauri::async_runtime::spawn_blocking(move || {
        rx.recv_timeout(TIMEOUT)
            .map_err(|_| "target_info_timeout".to_string())?
    })
    .await
    .map_err(|e| e.to_string())??;
    parse_target_id(&reply)
}

#[cfg(not(windows))]
async fn get_target_id(_app: &AppHandle, _tab_id: &str) -> Result<String, String> {
    Err("bind_unsupported_platform".to_string())
}

fn client() -> Result<reqwest::Client, String> {
    // reqwest is built with `rustls-no-provider`; `ring` is already in the build for the updater.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| format!("daemon_client: {e}"))
}

/// One call to the bind route; a non-2xx reply becomes `daemon_<status>: <body>`.
async fn call_daemon(
    method: reqwest::Method,
    tab_id: &str,
    body: Option<&BindBody>,
) -> Result<(), String> {
    let token = crate::get_daemon_token()?;
    let url = format!("{DAEMON_URL}{}", bind_path(tab_id));
    let mut request = client()?.request(method, url).bearer_auth(token);
    if let Some(body) = body {
        let json = serde_json::to_string(body).map_err(|e| e.to_string())?;
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json);
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("daemon_unreachable: {e}"))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let text = response.text().await.unwrap_or_default();
    Err(format!("daemon_{}: {text}", status.as_u16()))
}

/// Binds the owner tab `tab_id` (currently showing `url`) to a conversation or a tree.
/// `project` is the project of that conversation or tree (`null` = none), used for the scope rule.
#[tauri::command]
pub async fn browser_tab_bind(
    app: AppHandle,
    tab_id: String,
    conversation_id: Option<String>,
    tree_id: Option<String>,
    project: Option<String>,
    url: String,
) -> Result<(), String> {
    check_tab_id(&tab_id)?;
    check_subject(conversation_id.as_deref(), tree_id.as_deref())?;
    let (tab_project, role) = tab_scope(&app, &tab_id)?;
    check_bind_scope(tab_project.as_deref(), role, project.as_deref())?;
    let target_id = get_target_id(&app, &tab_id).await?;
    let body = BindBody {
        conversation_id,
        tree_id,
        target_id,
        url,
    };
    call_daemon(reqwest::Method::POST, &tab_id, Some(&body)).await
}

/// Removes the binding of the tab `tab_id`.
#[tauri::command]
pub async fn browser_tab_unbind(tab_id: String) -> Result<(), String> {
    check_tab_id(&tab_id)?;
    call_daemon(reqwest::Method::DELETE, &tab_id, None).await
}

/// The owner CDP endpoint of a project (`null` = no project), or `null` if that environment is not
/// built yet or has no CDP. `register` carries it to the daemon.
#[tauri::command]
pub fn browser_owner_cdp(app: AppHandle, project: Option<String>) -> Option<String> {
    owner_cdp_of(&app, project.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_rule_for_owner_tabs() {
        // A tab of project X binds only to X.
        assert!(check_bind_scope(Some("p1"), Role::Owner, Some("p1")).is_ok());
        assert_eq!(
            check_bind_scope(Some("p1"), Role::Owner, Some("p2")),
            Err("bind_scope_mismatch".to_string())
        );
        assert_eq!(
            check_bind_scope(Some("p1"), Role::Owner, None),
            Err("bind_scope_mismatch".to_string())
        );
        // A tab with no project binds to any project, or to none.
        assert!(check_bind_scope(None, Role::Owner, Some("p1")).is_ok());
        assert!(check_bind_scope(None, Role::Owner, Some("p2")).is_ok());
        assert!(check_bind_scope(None, Role::Owner, None).is_ok());
    }

    #[test]
    fn agent_tabs_are_never_bindable() {
        for tab in [None, Some("p1")] {
            assert_eq!(
                check_bind_scope(tab, Role::Agent, tab),
                Err("bind_not_owner_tab".to_string())
            );
        }
    }

    #[test]
    fn subject_is_exactly_one_non_empty_id() {
        assert!(check_subject(Some("c1"), None).is_ok());
        assert!(check_subject(None, Some("t1")).is_ok());
        // A blank id counts as absent, so " " + "t1" is a valid tree subject.
        assert!(check_subject(Some(" "), Some("t1")).is_ok());
        for (c, t) in [
            (None, None),
            (Some("c1"), Some("t1")),
            (Some(""), None),
            (None, Some("  ")),
        ] {
            assert_eq!(
                check_subject(c, t),
                Err("bind_subject_invalid".to_string()),
                "{c:?} {t:?}"
            );
        }
    }

    #[test]
    fn bind_path_carries_the_tab() {
        assert_eq!(bind_path("t-1"), "/browser/embedded/tabs/t-1/bind");
    }

    #[test]
    fn body_sends_exactly_one_subject() {
        let body = BindBody {
            conversation_id: Some("c1".into()),
            tree_id: None,
            target_id: "T".into(),
            url: "https://a.b/".into(),
        };
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            serde_json::json!({"conversation_id": "c1", "target_id": "T", "url": "https://a.b/"})
        );
        let body = BindBody {
            conversation_id: None,
            tree_id: Some("t1".into()),
            target_id: "T".into(),
            url: "u".into(),
        };
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            serde_json::json!({"tree_id": "t1", "target_id": "T", "url": "u"})
        );
    }

    #[test]
    fn target_id_is_read_from_target_info() {
        assert_eq!(
            parse_target_id(r#"{"targetInfo":{"targetId":"ABC123","type":"page"}}"#),
            Ok("ABC123".to_string())
        );
        for bad in ["", "{}", "not json", r#"{"targetInfo":{"targetId":""}}"#] {
            assert_eq!(
                parse_target_id(bad),
                Err("target_info_invalid".to_string()),
                "{bad}"
            );
        }
    }
}
