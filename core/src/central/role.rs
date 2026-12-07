//! The role of this daemon in the central/nodes arrangement, kept in `schema_meta`.

use sqlx::SqlitePool;

use super::{ROLE_KEY, meta_get, meta_set};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Central,
    Node,
    Unset,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Central => "central",
            Role::Node => "node",
            Role::Unset => "unset",
        }
    }

    /// `None` for anything but the three names.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(text: &str) -> Option<Role> {
        match text {
            "central" => Some(Role::Central),
            "node" => Some(Role::Node),
            "unset" => Some(Role::Unset),
            _ => None,
        }
    }
}

/// The stored role; `Unset` when none was ever chosen (or the stored text is not a role).
pub async fn get(pool: &SqlitePool) -> sqlx::Result<Role> {
    Ok(meta_get(pool, ROLE_KEY)
        .await?
        .and_then(|text| Role::from_str(&text))
        .unwrap_or(Role::Unset))
}

pub async fn set(pool: &SqlitePool, role: Role) -> sqlx::Result<()> {
    meta_set(pool, ROLE_KEY, role.as_str()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn role_defaults_to_unset_and_survives_a_second_read() {
        let pool = crate::testdb::fresh_pool().await;
        assert_eq!(get(&pool).await.unwrap(), Role::Unset);
        set(&pool, Role::Central).await.unwrap();
        assert_eq!(get(&pool).await.unwrap(), Role::Central);
        assert_eq!(get(&pool).await.unwrap(), Role::Central);
    }
}
