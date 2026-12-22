//! The post-merge commit strip (diagramas vivos D4): per project, the commits the gate has an
//! opinion about, in the order they landed.
//!
//! The strip is read from `postgate_state` alone. `covered` and `held` are different things and
//! stay different: a commit is *covered* when a green measurement of a later tree vouches for it
//! (`covered_sha`), and *held* when the gate chose not to measure it yet (`held_note`). A probe is
//! the bisection's measurement of one commit; its quality is green, red or inconclusive, and an
//! inconclusive probe is never rounded to either side.

use serde::Serialize;

/// What a bisection probe said about one commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeQuality {
    Green,
    Red,
    Inconclusive,
}

impl ProbeQuality {
    fn parse(raw: &str) -> Option<Self> {
        match raw.to_ascii_lowercase().as_str() {
            "green" => Some(Self::Green),
            "red" => Some(Self::Red),
            "inconclusive" => Some(Self::Inconclusive),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StripProbe {
    pub sha: String,
    pub quality: ProbeQuality,
}

/// One project's strip. Every sha field is `None` when the gate has not got there yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitStrip {
    pub project_id: String,
    pub target: String,
    pub last_green_sha: Option<String>,
    pub red_since_sha: Option<String>,
    pub running_sha: Option<String>,
    pub tip_sha: Option<String>,
    /// Vouched for by a green measurement of a later tree. Not the same as measured.
    pub covered_sha: Option<String>,
    /// Why the gate is not measuring: `Some` means held, whatever `covered_sha` says.
    pub held_note: Option<String>,
    pub culprit_sha: Option<String>,
    pub probes: Vec<StripProbe>,
}

type Row = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
);

fn decode_probes(project: &str, raw: &str) -> Vec<StripProbe> {
    let pairs: Vec<(String, String)> = serde_json::from_str(raw).unwrap_or_else(|error| {
        tracing::warn!(project, %error, "undecodable probes in postgate_state; reading as empty");
        Vec::new()
    });
    pairs
        .into_iter()
        .filter_map(|(sha, quality)| {
            ProbeQuality::parse(&quality).map(|quality| StripProbe { sha, quality })
        })
        .collect()
}

/// The strips of every project the gate knows, by project id.
pub async fn list_strips(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<CommitStrip>> {
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT project_id, target, last_green_sha, red_since_sha, running_sha,
                last_attempted_sha, covered_sha, held_note, culprit_sha, probes
           FROM postgate_state ORDER BY project_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                project_id,
                target,
                last_green_sha,
                red_since_sha,
                running_sha,
                tip_sha,
                covered_sha,
                held_note,
                culprit_sha,
                probes,
            )| {
                let probes = decode_probes(&project_id, &probes);
                CommitStrip {
                    project_id,
                    target,
                    last_green_sha,
                    red_since_sha,
                    running_sha,
                    tip_sha,
                    covered_sha,
                    held_note,
                    culprit_sha,
                    probes,
                }
            },
        )
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_probe_keeps_its_quality_and_an_unknown_one_is_dropped() {
        let probes = decode_probes(
            "p",
            r#"[["a","green"],["b","red"],["c","inconclusive"],["d","weird"]]"#,
        );
        let got: Vec<(&str, ProbeQuality)> =
            probes.iter().map(|p| (p.sha.as_str(), p.quality)).collect();
        assert_eq!(
            got,
            vec![
                ("a", ProbeQuality::Green),
                ("b", ProbeQuality::Red),
                ("c", ProbeQuality::Inconclusive)
            ]
        );
    }

    #[tokio::test]
    async fn covered_and_held_are_read_apart_and_probes_come_with_their_quality() {
        let pool = crate::testdb::fresh_pool().await;
        sqlx::query(
            "INSERT INTO postgate_state (project_id, target, last_green_sha, red_since_sha,
                                         last_attempted_sha, covered_sha, held_note, probes)
             VALUES ('p', 'master', 'g1', 'r1', 't1', 'c1', NULL, '[[\"b1\",\"red\"],[\"b2\",\"inconclusive\"]]'),
                    ('q', 'master', NULL, NULL, NULL, NULL, 'waiting for the queue', '[]')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let strips = list_strips(&pool).await.unwrap();

        assert_eq!(strips.len(), 2);
        assert_eq!(strips[0].covered_sha.as_deref(), Some("c1"));
        assert_eq!(strips[0].held_note, None);
        assert_eq!(strips[0].tip_sha.as_deref(), Some("t1"));
        assert_eq!(strips[0].probes[1].quality, ProbeQuality::Inconclusive);
        assert_eq!(strips[1].covered_sha, None);
        assert_eq!(
            strips[1].held_note.as_deref(),
            Some("waiting for the queue")
        );
    }
}
