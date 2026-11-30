//! The plan a plan node writes: `plan.json`, its items and the dependency graph between them.

use super::*;

/// Why a plan node produced no usable queue.
///
/// `Absent` and an empty `items` list are different: the first is a node that produced nothing (a
/// failure), the second a node that looked and found no work.
#[derive(Debug)]
pub enum PlanError {
    Absent,
    Unreadable(String),
    /// The plan parsed and the graph in it does not hold up. Its own variant, since it is a node that
    /// answered the wrong thing, not one that wrote non-JSON; the message names the offending item.
    Rejected(String),
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PlanError::Absent => write!(formatter, "the plan node wrote no plan.json"),
            PlanError::Unreadable(reason) => write!(formatter, "plan.json is unreadable: {reason}"),
            PlanError::Rejected(reason) => write!(formatter, "the plan was refused: {reason}"),
        }
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct PlanFile {
    /// Absent when a replan node wrote `{"done": true}`. A plan node always writes it, so the
    /// default is what makes ONE shape read both files — and what makes a plan node that forgot the
    /// key indistinguishable from one that found nothing, which is the reading `parse_plan`'s caller
    /// already treats as a successful empty night.
    #[serde(default)]
    pub(super) items: Vec<PlanItem>,
    /// A replan node saying the work is over. `#[serde(default)]` so a plan node's file, which never
    /// carries it, reads as `false` rather than as a parse failure.
    #[serde(default)]
    pub(super) done: bool,
    /// Why it is over, in the node's own words; kept for the feed.
    #[serde(default)]
    pub(super) why: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(super) struct PlanItem {
    /// The unfinished items this one takes over, numbered as the replan prompt lists them
    /// (one-based). Only a replan is shown any, so only a replan's items carry this.
    #[serde(default)]
    pub(super) replaces: Vec<i64>,
    pub(super) description: String,
    /// `Option`: an absent key is not an empty list. With a team an empty list means "touches nothing
    /// shared", while an absent key is an unanswered question; read as empty it would serialise the job.
    #[serde(default)]
    pub(super) files: Option<Vec<String>>,
    /// Which earlier items this one may not start before, by global ordinal. `Option` like `files`: an
    /// absent key read as empty would start work on top of work that has not landed.
    #[serde(default)]
    pub(super) depends_on: Option<Vec<i64>>,
    /// Which member of the team works this item: required with a team, never read without one. There is
    /// no fallback member, so the assignment stays the director's alone.
    #[serde(default)]
    pub(super) agent_id: Option<String>,
}

/// One item of the queue: what to do, and where the planner guessed it lives.
#[derive(Debug, PartialEq, Eq)]
pub struct PlannedItem {
    pub description: String,
    /// Empty when the planner named nothing. A hint and not a boundary — it is where the implement
    /// node starts looking, never the extent of what it may touch.
    pub files: Vec<String>,
    /// The global ordinals this item may not start before. Empty for a plan with no graph in it,
    /// which is every plan a job without a team produces.
    pub depends_on: Vec<i64>,
    /// Who works it, checked against the team's roster. `None` for every plan of every job without
    /// a team, which is the whole of what makes those jobs read here exactly as they always did.
    pub agent_id: Option<String>,
}

/// A validated work queue, plus however much of it did not fit.
#[derive(Debug, PartialEq, Eq)]
pub struct PlannedItems {
    /// Every unfinished item the plan says it takes over, as zero-based ordinals.
    pub replaces: Vec<usize>,
    pub items: Vec<PlannedItem>,
    /// Items the daemon's ceiling cut. Carried rather than discarded so the feed can say what was
    /// left out — a queue silently trimmed reads downstream as the whole of what the planner found.
    pub dropped: usize,
    /// A replan node declaring the work over, and why. Distinct from an empty `items`: one ends the job
    /// now, the other only feeds the dry-round counter.
    pub done: Option<String>,
}

/// A dependency list on its way into the row, or NULL when there is nothing to say (a checked list
/// that is empty means the item waits for nobody).
pub(super) fn edges(depends_on: &[i64]) -> Option<String> {
    (!depends_on.is_empty())
        .then(|| serde_json::to_string(depends_on).ok())
        .flatten()
}

/// The graph rules this job's next plan is held to, or `None` for a job with no team. Read when the plan
/// is read, not earlier: the first ordinal and the roster both move between rounds.
pub(super) async fn graph_rules(pool: &SqlitePool, job: &JobRow) -> Option<Graph> {
    let team: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT team_id FROM jobs WHERE id = ?")
            .bind(job.id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten();
    let team = team?;

    // The same expression `ingest_replan` uses to hand out ordinals, asked here so the number the
    // plan is checked against is the number the plan will be given.
    let first_ordinal: i64 = next_ordinal(pool, job.id, "implement").await.unwrap_or(0);
    Some(Graph {
        first_ordinal: first_ordinal.max(0) as usize,
        roster: roster_of(pool, &team).await,
    })
}

/// Everyone this team's director may give work to, with the line it chooses them by.
///
/// The director is on its own roster: a team of one is a valid way to ask for parallel work. The
/// `UNION` orders and de-duplicates, so the prompt lists the same people in the same order each round.
pub(super) async fn roster_of(pool: &SqlitePool, team_id: &str) -> Vec<TeamMate> {
    sqlx::query_as::<_, (String, String)>(
        "SELECT agents.id, agents.speciality FROM agents
          WHERE agents.id IN (
                SELECT agent_id FROM team_members WHERE team_id = ?
                UNION
                SELECT director_agent_id FROM teams WHERE id = ?)
          ORDER BY agents.id",
    )
    .bind(team_id)
    .bind(team_id)
    .fetch_all(pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|(id, speciality)| TeamMate { id, speciality })
    .collect()
}

/// One name a director may put on an item, and the line it decides by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamMate {
    pub id: String,
    /// One line, and load-bearing rather than decoration — `agent.rs:11` says so. It is the whole of
    /// what the director is shown about each member, and the whole of what it chooses on.
    pub speciality: String,
}

/// The rules a plan is held to when a team wrote it, and the facts those rules need. Present only for a
/// job a team directs: without a team the items share one checkout and run one at a time.
#[derive(Debug, Clone)]
pub struct Graph {
    /// The global ordinal the FIRST item of this round will be given. Ordinals continue across rounds,
    /// so `depends_on` is range-checked against it; the prompt is told the same number.
    pub first_ordinal: usize,
    /// Who may be given work, and what each of them is for. Empty only if every agent was deleted; an
    /// empty roster refuses every plan and the message says so.
    pub roster: Vec<TeamMate>,
}

impl Graph {
    /// PURE: the three keys of one planned item, checked, or the reason the whole plan is refused.
    pub(super) fn check(
        &self,
        index: usize,
        description: &str,
        files: Option<Vec<String>>,
        depends_on: Option<Vec<i64>>,
        agent_id: Option<String>,
    ) -> Result<(Vec<String>, Vec<i64>, String), PlanError> {
        let named = || description.chars().take(60).collect::<String>();
        let Some(files) = files else {
            return Err(PlanError::Rejected(format!(
                "item {} (`{}`) names no `files`. With a team every item has to say what it will                  touch, because that is the only thing that can tell two items apart before either                  of them has run",
                index + 1,
                named()
            )));
        };
        if files.is_empty() {
            return Err(PlanError::Rejected(format!(
                "item {} (`{}`) declares an empty `files`. An item that touches nothing overlaps                  with everything, so the queue would run it alone — which is slower than not                  splitting the work at all",
                index + 1,
                named()
            )));
        }
        let Some(depends_on) = depends_on else {
            return Err(PlanError::Rejected(format!(
                "item {} (`{}`) names no `depends_on`. An absent list is not an empty one: read as                  empty it would say this item may start beside everything, and work would be built                  on work that has not landed. Write `[]` to say it depends on nothing",
                index + 1,
                named()
            )));
        };

        // **Every dependency must be an EARLIER ordinal**, which is a range check and a cycle check
        // at once. A graph whose edges only ever point backwards cannot contain a cycle, so there is
        // nothing here to walk and nothing to get wrong — where a general cycle detector is a second
        // algorithm that has to agree with this one about what an edge is. The director must list items
        // in dependency order.
        let own = (self.first_ordinal + index) as i64;
        for dependency in &depends_on {
            if *dependency < 0 || *dependency >= own {
                return Err(PlanError::Rejected(format!(
                    "item {} (`{}`) is ordinal {own} and depends on {dependency}, which is not an                      earlier item of this job. Dependencies point backwards only — list an item                      after everything it needs — and the ordinals of this round start at {}",
                    index + 1,
                    named(),
                    self.first_ordinal
                )));
            }
        }

        // Named last of the three because it is the one a director can get wrong while meaning
        // well: the other two are shapes, and this is a name that has to exist. The message carries
        // the roster, because "no such member" without saying who there IS costs the next round to
        // discover.
        let Some(agent_id) = agent_id else {
            return Err(PlanError::Rejected(format!(
                "item {} (`{}`) names no `agent_id`. With a team every item is given to somebody:                  {}",
                index + 1,
                named(),
                self.who()
            )));
        };
        if !self.roster.iter().any(|mate| mate.id == agent_id) {
            return Err(PlanError::Rejected(format!(
                "item {} (`{}`) is given to `{agent_id}`, who is not on this team: {}",
                index + 1,
                named(),
                self.who()
            )));
        }
        Ok((files, depends_on, agent_id))
    }

    /// The roster as a sentence for a prompt, one member per line (a list to choose FROM). An empty roster
    /// gets a different sentence: nobody to answer with is the owner's problem, not the director's.
    pub(super) fn introduce(&self) -> String {
        if self.roster.is_empty() {
            // Reachable only if the team's every agent has been deleted, which `foreign_keys` makes
            // very nearly impossible. Said plainly anyway: a director told "the team is:" followed
            // by nothing invents a name, and the plan is refused for a reason that reads as its
            // own fault.
            return "This team has no members on record, so there is nobody to give the work to \
                    and any plan will be refused. Say so instead of guessing at a name."
                .to_owned();
        }
        format!(
            "The team is:\n{}\n",
            self.roster
                .iter()
                .map(|mate| format!("  {} — {}", mate.id, mate.speciality))
                .collect::<Vec<_>>()
                .join("\n")
        )
    }

    /// The roster as a sentence, for the two refusals that have to name it.
    pub(super) fn who(&self) -> String {
        if self.roster.is_empty() {
            return "this team has no members and no director, so there is nobody to give it to"
                .to_owned();
        }
        format!(
            "the team is {}",
            self.roster
                .iter()
                .map(|mate| format!("`{}` ({})", mate.id, mate.speciality))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

/// Reads the queue a plan node produced. Takes bytes, not a path, so "the file was missing" is the
/// caller's `None` and not inferred from an IO error. One bad row refuses the whole plan rather than
/// dropping the row, which would leave a queue that looks complete.
pub fn parse_plan(
    contents: Option<&[u8]>,
    max_items: usize,
    graph: Option<&Graph>,
) -> Result<PlannedItems, PlanError> {
    let bytes = contents.ok_or(PlanError::Absent)?;
    let parsed: PlanFile =
        serde_json::from_slice(bytes).map_err(|error| PlanError::Unreadable(error.to_string()))?;

    let total = parsed.items.len();
    let mut items = Vec::with_capacity(total.min(max_items));
    let mut replaced: Vec<usize> = Vec::new();
    for (index, item) in parsed.items.into_iter().take(max_items).enumerate() {
        let PlanItem {
            description,
            replaces,
            files,
            depends_on,
            agent_id,
        } = item;
        // A zero or a negative names no item the prompt listed, so it names nothing.
        replaced.extend(
            replaces
                .into_iter()
                .filter(|number| *number >= 1)
                .map(|number| (number - 1) as usize),
        );
        let (files, depends_on, agent_id) = match graph {
            Some(graph) => {
                let (files, depends_on, agent_id) =
                    graph.check(index, &description, files, depends_on, agent_id)?;
                (files, depends_on, Some(agent_id))
            }
            // No team, no graph. None of the keys means anything here and an absent one is not an
            // answer anybody was owed — which is what every plan written before this parsing relies
            // on.
            None => (files.unwrap_or_default(), Vec::new(), None),
        };
        items.push(PlannedItem {
            description,
            files,
            depends_on,
            agent_id,
        });
    }

    replaced.sort_unstable();
    replaced.dedup();
    Ok(PlannedItems {
        replaces: replaced,
        dropped: total - items.len(),
        items,
        // `done` wins over any items alongside it, and the alternative would be worse in both
        // directions: honouring the items would queue work the node just said was unnecessary, and
        // treating the pair as malformed would fail a job over a node being redundant.
        done: parsed
            .done
            .then(|| parsed.why.unwrap_or_else(|| "no reason given".to_owned())),
    })
}
