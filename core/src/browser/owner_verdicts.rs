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
/// The longest `stopped[].url`, in bytes, as the sidecar cuts its own.
const MAX_STOPPED_URL: usize = 300;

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
            // In front: a previous act's blocks count, so the cut must not drop them.
            list.splice(0..0, earlier);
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

/// `scheme://host[:port]/path` of an http(s) or ws(s) address, cut to [`MAX_STOPPED_URL`]: no
/// credentials, query or fragment.
fn bare_url(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "ws" | "wss") {
        return None;
    }
    let host = parsed.host_str()?;
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let mut bare = format!("{}://{host}{port}{}", parsed.scheme(), parsed.path());
    if bare.len() > MAX_STOPPED_URL {
        // `floor_char_boundary` is unstable, so the cut is found by walking back to one.
        let mut cut = MAX_STOPPED_URL;
        while cut > 0 && !bare.is_char_boundary(cut) {
            cut -= 1;
        }
        bare.truncate(cut);
    }
    Some(bare)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn earlier(url: &str) -> Decided {
        Decided {
            site: "other.org".into(),
            url: url.into(),
            verdict: Verdict::Denied,
            earlier: true,
            asked: false,
        }
    }

    #[test]
    fn an_earlier_denial_survives_a_full_stopped_list() {
        let full: Vec<Value> = (0..MAX_STOPPED)
            .map(|_| json!({ "consequence": "page-request", "attribution": "during" }))
            .collect();
        let mut value = json!({ "outcome": "done", "stopped": full });
        apply(&mut value, &[earlier("https://other.org/a")], true);
        let stopped = value["stopped"].as_array().unwrap();
        assert_eq!(stopped.len(), MAX_STOPPED);
        assert_eq!(stopped[0]["consequence"], "site_denied");
        assert_eq!(stopped[0]["attribution"], "previous-act");
    }

    #[test]
    fn a_stopped_url_is_cut_and_only_web_schemes_are_listed() {
        let long = format!("https://other.org/{}", "a".repeat(1000));
        assert_eq!(bare_url(&long).unwrap().len(), MAX_STOPPED_URL);
        assert_eq!(
            bare_url("wss://other.org/s?k=1").as_deref(),
            Some("wss://other.org/s")
        );
        for url in [
            "file://host/etc/passwd",
            "ftp://other.org/a",
            "data:text/plain,x",
        ] {
            assert_eq!(bare_url(url), None, "{url}");
        }
    }
}
