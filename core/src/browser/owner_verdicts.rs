//! What the owner's answer to a held cross-site navigation does to the answer of the verb that met
//! it. Pure: [`super::owner_tabs_routes`] asks and answers the sidecar, and this writes the result.
//!
//! A navigation held **during an act** and not allowed turns that act into a refusal, keeping what
//! it did (`performed`, `writes`, `dialogs`). One held **before** the act belongs to an earlier one:
//! the outcome stands and the navigation is listed in `stopped`. The other verbs keep their result
//! and only gain the `navigation` note.

use serde_json::{Value, json};

const DENIED: &str = "the navigation to another site was not allowed; do not repeat the action";
const PENDING: &str = "the owner has not allowed this site yet; the question is in their decision \
                       inbox. Wait for the answer and take a snapshot; do not repeat the action";
/// The most entries `stopped` carries.
const MAX_STOPPED: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    Allowed,
    Denied,
    /// Refused for now: the inbox decision with this id asks the owner.
    Pending(String),
}

impl Verdict {
    /// An approval the sidecar did not accept (its hold ran out, the session is gone, the call
    /// failed) let nothing through.
    pub(super) fn answered(allow: bool, accepted: bool) -> Self {
        if allow && accepted {
            Self::Allowed
        } else {
            Self::Denied
        }
    }

    /// A tab nobody is looking at: the question waits in the inbox, if it could be put there.
    pub(super) fn hidden(decision_id: Option<String>) -> Self {
        decision_id.map_or(Self::Denied, Self::Pending)
    }
}

#[derive(Debug, Clone)]
pub(super) struct Decided {
    pub(super) site: String,
    pub(super) url: String,
    pub(super) verdict: Verdict,
    /// Held before this verb ran.
    pub(super) earlier: bool,
    /// The owner was asked while the verb waited.
    pub(super) asked: bool,
}

/// Writes the verdicts into the verb's answer.
pub(super) fn apply(value: &mut Value, decided: &[Decided], is_act: bool) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let noted = decided
        .iter()
        .find(|nav| nav.verdict != Verdict::Allowed)
        .or_else(|| decided.iter().find(|nav| nav.asked));
    if let Some(nav) = noted {
        let mut note = json!({ "site": nav.site, "allowed": nav.verdict == Verdict::Allowed });
        if let Verdict::Pending(decision_id) = &nav.verdict {
            note["decision_id"] = json!(decision_id);
            note["detail"] = json!(PENDING);
        }
        object.insert("navigation".to_owned(), note);
    }
    if !is_act {
        return;
    }

    let earlier: Vec<Value> = decided
        .iter()
        .filter(|nav| nav.earlier && nav.verdict != Verdict::Allowed)
        .map(stopped_entry)
        .collect();
    if !earlier.is_empty() {
        let stopped = object.entry("stopped").or_insert_with(|| json!([]));
        if let Some(list) = stopped.as_array_mut() {
            list.extend(earlier);
            list.truncate(MAX_STOPPED);
        }
    }

    // A denial outranks a question still open: it is final.
    let during = |wanted: fn(&Verdict) -> bool| {
        decided
            .iter()
            .find(move |nav| !nav.earlier && wanted(&nav.verdict))
    };
    let Some(nav) = during(|verdict| *verdict == Verdict::Denied)
        .or_else(|| during(|verdict| matches!(verdict, Verdict::Pending(_))))
    else {
        return;
    };
    let refusal = match &nav.verdict {
        Verdict::Pending(decision_id) => json!({
            "consequence": "site_pending",
            "detail": PENDING,
            "next": "none",
            "site": nav.site,
            "decision_id": decision_id,
        }),
        _ => json!({ "consequence": "site_denied", "detail": DENIED, "next": "none" }),
    };
    object.insert("outcome".to_owned(), json!("refused"));
    object.insert("refusal".to_owned(), refusal);
    object.remove("field_matches");
}

fn stopped_entry(nav: &Decided) -> Value {
    let consequence = match nav.verdict {
        Verdict::Pending(_) => "site_pending",
        _ => "site_denied",
    };
    let mut entry = json!({ "consequence": consequence, "attribution": "previous-act" });
    if let Some(url) = bare_url(&nav.url) {
        entry["url"] = json!(url);
    }
    entry
}

/// `scheme://host[:port]/path`: no credentials, query or fragment.
fn bare_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    Some(format!(
        "{}://{host}{port}{}",
        parsed.scheme(),
        parsed.path()
    ))
}
