//! `LiveState`: what the router is allowed to know about the world on one turn.
//!
//! Rebuilt every turn by the caller from routes the screen already calls, never cached between
//! turns (spec §4). This file only holds the shape and enforces the three limits; fetching is
//! somebody else's job, which is what keeps the router free of I/O.

use serde::{Deserialize, Serialize};

/// Most rows of live work shown to the router.
pub const MAX_WORKING_ROWS: usize = 10;
/// Most ids in focus.
pub const MAX_FOCUS_IDS: usize = 2;
/// Most previous turns of conversation shown.
pub const MAX_RECENT_TURNS: usize = 6;

/// One live run the owner could be talking about. The router refers to it by position or by this
/// id, and an id that is not in `LiveState::working` does not exist as far as routing goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingRow {
    pub id: String,
    /// One line, as the screen shows it.
    pub label: String,
}

/// Where a decided turn went. `Question` is a spoken question and means no call is made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Destination {
    /// A live run, always an id found in `LiveState::working`.
    Run(String),
    /// The chat that has focus; also where everything falls back when the router model is down.
    FocusedChat,
    /// The large model with hands (spec §5), woken by `ask` and `create`.
    Supervisor,
    /// Nothing is called; this is said out loud.
    Question(String),
}

/// What the owner meant to do.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    Steer,
    Ask,
    Create,
    Correct,
}

/// The turn before this one, as the router decided it. `correct` inherits it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviousTurn {
    pub destination: Destination,
    pub intent: Intent,
}

/// What the owner is looking at.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Focus {
    /// Run ids on screen, at most [`MAX_FOCUS_IDS`].
    pub ids: Vec<String>,
    pub previous: Option<PreviousTurn>,
}

/// One earlier exchange, for context only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentTurn {
    pub sentence: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveState {
    pub working: Vec<WorkingRow>,
    pub focus: Focus,
    pub recent: Vec<RecentTurn>,
}

impl LiveState {
    /// Builds the state for one turn, truncating to the limits: the first rows of `working` and
    /// the first focus ids, but the LAST turns of `recent` (the newest are the ones that matter).
    pub fn build(
        mut working: Vec<WorkingRow>,
        mut focus: Focus,
        mut recent: Vec<RecentTurn>,
    ) -> Self {
        working.truncate(MAX_WORKING_ROWS);
        focus.ids.truncate(MAX_FOCUS_IDS);
        if recent.len() > MAX_RECENT_TURNS {
            recent.drain(..recent.len() - MAX_RECENT_TURNS);
        }
        Self {
            working,
            focus,
            recent,
        }
    }

    /// The row a live id names, if any.
    pub fn row_by_id(&self, id: &str) -> Option<&WorkingRow> {
        self.working.iter().find(|row| row.id == id)
    }
}
