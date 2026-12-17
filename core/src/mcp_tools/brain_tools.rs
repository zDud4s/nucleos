//! The brain tree tools: the reads `brain_ls`, `brain_read` and `brain_search`, and the writes
//! `brain_write` (only proposes a lesson) and `brain_move` (lessons only). They only translate;
//! `brain_tree` decides what an agent may see and do.

use super::*;

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrainLsParams {
    /// The folder, names joined by "/" with none leading or trailing. Omit for the root.
    pub(super) path: Option<String>,
    /// The `cursor` of the previous page, to get the next one.
    pub(super) cursor: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrainReadParams {
    /// A folder or item path, as `brain_ls` or `brain_search` returned it. "" is the root.
    pub(super) path: String,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrainSearchParams {
    /// The words to look for.
    pub(super) q: String,
    /// Only under this folder. Omit to search everywhere.
    pub(super) path: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrainWriteParams {
    /// The folder the lesson belongs in, names joined by "/". Omit for the Inbox.
    pub(super) path: Option<String>,
    /// A short title.
    pub(super) title: String,
    /// The lesson, at most 4000 characters.
    pub(super) body: String,
    /// The project the lesson is about. Omit for a lesson that holds everywhere.
    pub(super) project: Option<String>,
}

#[derive(serde::Deserialize, rmcp::schemars::JsonSchema)]
pub(super) struct BrainMoveParams {
    /// The lesson's path, as `brain_ls` or `brain_search` returned it.
    pub(super) from: String,
    /// The folder to move it to.
    pub(super) to: String,
}

#[tool_router(router = brain_tools, vis = "pub(super)")]
impl NucleosTools {
    #[tool(
        description = "List one folder of the owner's brain: its subfolders, lessons and notes, \
                       100 to a page. Each entry has the path to pass to brain_read and a short \
                       digest. Notes show only in folders the owner opened to agents."
    )]
    pub(super) async fn brain_ls(
        &self,
        Parameters(BrainLsParams { path, cursor }): Parameters<BrainLsParams>,
    ) -> String {
        let path = path.unwrap_or_default();
        json_result(self.client.brain_ls(&path, cursor.as_deref()).await)
    }

    #[tool(
        description = "Read one path of the owner's brain: a folder gives the text the owner wrote \
                       for it and its counts; a lesson or note gives its title and body."
    )]
    pub(super) async fn brain_read(
        &self,
        Parameters(BrainReadParams { path }): Parameters<BrainReadParams>,
    ) -> String {
        json_result(self.client.brain_read(&path).await)
    }

    #[tool(
        description = "Search the owner's brain by words, optionally under one folder. Returns at \
                       most 20 hits, each with the path to pass to brain_read and a snippet."
    )]
    pub(super) async fn brain_search(
        &self,
        Parameters(BrainSearchParams { q, path }): Parameters<BrainSearchParams>,
    ) -> String {
        json_result(self.client.brain_search(&q, path.as_deref()).await)
    }

    #[tool(
        description = "Propose one lesson for the owner's brain. It is only proposed: it stays out \
                       of every prompt until the owner approves it, and the owner can change its \
                       folder then. Give the folder you think it belongs in (a folder the owner \
                       opened to agents); otherwise it goes to the Inbox. The body is at most 4000 \
                       characters. Returns its path and status \"proposed\"."
    )]
    pub(super) async fn brain_write(
        &self,
        Parameters(BrainWriteParams {
            path,
            title,
            body,
            project,
        }): Parameters<BrainWriteParams>,
    ) -> String {
        let path = path.unwrap_or_default();
        json_result(
            self.client
                .brain_write(&path, &title, &body, project.as_deref())
                .await,
        )
    }

    #[tool(
        description = "Move one lesson to another folder of the owner's brain, by the lesson's \
                       path and a folder the owner opened to agents. Only the folder changes. \
                       Notes and folders cannot be moved. Returns the lesson's new path."
    )]
    pub(super) async fn brain_move(
        &self,
        Parameters(BrainMoveParams { from, to }): Parameters<BrainMoveParams>,
    ) -> String {
        json_result(self.client.brain_move(&from, &to).await)
    }
}
