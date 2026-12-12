//! Where each category's feed lines go: the owner's `topics` entries and the `channel_topics`
//! rows. This file only reads; `lifecycle` creates and loses topics, `http` is the shell's view.

pub mod http;
pub mod lifecycle;
#[cfg(test)]
mod lifecycle_tests;
pub mod rename;
#[cfg(test)]
mod rename_tests;

use std::collections::BTreeMap;

use sqlx::{SqliteConnection, SqlitePool};

use crate::channels::routing::Category;

const ACTIVE_ROWS: &str = "SELECT category, conversation_ref FROM channel_topics \
     WHERE channel = ? AND state = 'active' AND conversation_ref IS NOT NULL";

/// The topics of one channel, loaded once per routing pass.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TopicMap(BTreeMap<Category, String>);

impl TopicMap {
    /// A configured value wins over an `active` row. Keys that name no category are ignored:
    /// a stored document is read leniently, so one can reach here.
    pub async fn load(
        pool: &SqlitePool,
        channel: &str,
        configured: &BTreeMap<String, String>,
    ) -> sqlx::Result<Self> {
        let rows: Vec<(String, String)> = sqlx::query_as(ACTIVE_ROWS)
            .bind(channel)
            .fetch_all(pool)
            .await?;
        Ok(Self::merge(rows, configured))
    }

    /// `load` inside the caller's transaction.
    pub async fn load_on(
        conn: &mut SqliteConnection,
        channel: &str,
        configured: &BTreeMap<String, String>,
    ) -> sqlx::Result<Self> {
        let rows: Vec<(String, String)> = sqlx::query_as(ACTIVE_ROWS)
            .bind(channel)
            .fetch_all(conn)
            .await?;
        Ok(Self::merge(rows, configured))
    }

    fn merge(rows: Vec<(String, String)>, configured: &BTreeMap<String, String>) -> Self {
        // Configured entries come last, so they replace the row of the same category.
        let configured = configured
            .iter()
            .map(|(key, conversation)| (key.clone(), conversation.clone()));
        Self(
            rows.into_iter()
                .chain(configured)
                .filter(|(_, conversation)| !conversation.trim().is_empty())
                .filter_map(|(key, conversation)| {
                    Category::from_key(&key).map(|category| (category, conversation))
                })
                .collect(),
        )
    }

    /// The category's own topic, else the fallback. Geral is always home.
    pub fn destination<'a>(&'a self, category: Category, home: &'a str) -> &'a str {
        if category == Category::Geral {
            return home;
        }
        match self.0.get(&category) {
            Some(topic) => topic,
            None => self.fallback(home),
        }
    }

    /// Where a line goes when its own topic cannot take it: the Outros topic, else home.
    pub fn fallback<'a>(&'a self, home: &'a str) -> &'a str {
        match self.0.get(&Category::Outros) {
            Some(topic) => topic,
            None => home,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn row(pool: &SqlitePool, category: &str, conversation: &str, state: &str) {
        sqlx::query(
            "INSERT INTO channel_topics \
             (channel, category, conversation_ref, name, state, created_at) \
             VALUES ('telegram', ?, ?, 'x', ?, '2026-12-02T00:00:00Z')",
        )
        .bind(category)
        .bind(conversation)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_configured_topic_wins_and_only_active_rows_count() {
        let pool = crate::testdb::fresh_pool().await;
        row(&pool, "trabalho", "row:1", "active").await;
        row(&pool, "limpeza", "row:2", "active").await;
        row(&pool, "falhas", "row:3", "stale").await;
        let configured = BTreeMap::from([("trabalho".to_owned(), "cfg:1".to_owned())]);

        let map = TopicMap::load(&pool, "telegram", &configured)
            .await
            .unwrap();

        assert_eq!(map.destination(Category::Trabalho, "home"), "cfg:1");
        assert_eq!(map.destination(Category::Limpeza, "home"), "row:2");
        assert_eq!(map.destination(Category::Falhas, "home"), "home");
        assert_eq!(map.fallback("home"), "home");
    }

    #[tokio::test]
    async fn a_category_without_a_topic_falls_back_to_outros_but_geral_stays_home() {
        let pool = crate::testdb::fresh_pool().await;
        row(&pool, "outros", "row:9", "active").await;

        let map = TopicMap::load(&pool, "telegram", &BTreeMap::new())
            .await
            .unwrap();

        assert_eq!(map.destination(Category::Falhas, "home"), "row:9");
        assert_eq!(map.destination(Category::Geral, "home"), "home");
        assert_eq!(map.fallback("home"), "row:9");
    }
}
