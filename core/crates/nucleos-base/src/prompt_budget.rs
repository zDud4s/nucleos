//! What a run's prompt cost us, split into the only two parts that can honestly be told apart.
//!
//! # Why there are two numbers here and not five
//!
//! The question is the one `/context` answers in the editor: of everything the model read before it
//! said a word, how much was the MCP tool schemas, the appended system prompt, the CLAUDE.md. Part
//! of that is answerable and part is not, and the shape of this module is the shape of that fact.
//!
//! **The stream gives no breakdown.** `runner::extract_usage` reads four totals — `input_tokens`,
//! `cache_read_input_tokens`, `cache_creation_input_tokens`, `num_turns` — and
//! `context_fill_from_line` reads two of them again. The `init` event's `tools` field is a list of
//! NAMES. No per-component split can be derived from what the CLI reports.
//!
//! **CLAUDE.md cannot be priced from here, ever, and that is not a gap to be filled later.** This
//! daemon never sends it. The only place this process reads a CLAUDE.md is
//! `hooks::project_guidance()`, capped at 4,000 characters, which feeds the auto-judge's own prompt
//! — a different model call. Whatever the CLI loads from CLAUDE.md, it loads on its own, at a size
//! we never see; sizing it from here would report a guess as a measurement.
//!
//! So: **what we authored, itemised — and one residual for everything else.** Do not split the
//! residual: a line saying "CLAUDE.md was N of the residual" is wrong however carefully computed,
//! because the daemon has no access to the input it would need. The residual keeps the tool schemas
//! out of it so that it can honestly contain everything else undivided.
//!
//! # The ruler
//!
//! Four characters to the token. There is no tokenizer in this repository. Every field and label
//! downstream says `estimate` and never `tokens`, as `sessions::Conversation::context_estimate`
//! does: wrong by tens of percent, right about the order of magnitude. That suffices for deciding
//! whether the part of the prompt we control is worth attacking, and not for anything like billing.

/// The four things this daemon writes into one CLI run's prompt, in characters.
///
/// In characters and not in tokens, all the way to the database column, because characters are what
/// was measured. The division by four lives in [`Self::total_estimate`] and in the SQL that reads
/// the column back, so the ruler stays in one place and old rows are not stuck with an older one.
///
/// The four are exactly what `runner::cli_args` puts on the command line, read from the same values.
/// A second source of truth would drift silently the day somebody changes a flag.
///
/// NOT here: `--allowedTools`, `--disallowedTools`, `--model` and the other flag/value pairs; they
/// are under a rounding error of one tool schema.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuthoredPrompt {
    /// The MCP tool schemas that were actually SENT in this run's prompt, from
    /// `mcp_tools::NucleosTools::advertised_schema_chars`.
    ///
    /// **Two different facts arrive here as zero, and neither is an unknown.** A run launched
    /// without `--mcp-config` is offered no tools by this daemon, so there is no schema block. A run
    /// whose schemas are DEFERRED was offered tools, but the CLI advertises them by name and fetches
    /// a schema only when the model asks, so the block is not in the prompt either.
    /// `runner::authored_prompt` holds the rule and `runner::schemas_are_deferred` the measurements;
    /// both zeros mean "this prompt did not carry the schemas".
    ///
    /// What the deferred run carries instead (the CLI's by-name listing) lands in the residual.
    /// **This module does not size it**: the daemon never sees that listing, and the only figure
    /// anyone has is a difference of two whole-prompt totals, which is a fit, not a measurement.
    pub schema_chars: usize,
    /// `--append-system-prompt`, appended to the CLI's own system prompt on EVERY turn of the run.
    /// Capped at `http::INSTRUCTIONS_CEILING` (8,000 characters) where it is stored.
    pub system_prompt_chars: usize,
    /// The `--agents` JSON, one argv element holding an object. Capped at
    /// `http::AGENTS_JSON_CEILING` (8,000 characters) at the door.
    pub agents_chars: usize,
    /// The prompt itself — the instruction this run was launched with. It travels as a positional
    /// argument or on stdin depending on `steerable`, and costs the same either way.
    pub prompt_chars: usize,
}

impl AuthoredPrompt {
    /// Everything above, added up. Saturating, because a wrapped total would report an enormous
    /// prompt as a tiny one.
    pub fn total_chars(&self) -> usize {
        self.schema_chars
            .saturating_add(self.system_prompt_chars)
            .saturating_add(self.agents_chars)
            .saturating_add(self.prompt_chars)
    }

    /// The same total under the four-characters-to-the-token ruler.
    ///
    /// `estimate` and never `tokens`, in the name and in every label that renders it.
    ///
    /// **No production caller today, by design.** The launch path stores `total_chars()` and the read
    /// path divides with [`estimate_from_chars`], so the ruler is applied once, at the far end. This
    /// is the same arithmetic for a caller that has the pieces in hand and skipped the database.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn total_estimate(&self) -> i64 {
        estimate_from_chars(self.total_chars() as i64)
    }
}

/// The four-characters-to-the-token ruler, in the one place it is allowed to live.
///
/// The database stores CHARACTERS (`runs.authored_prompt_chars`), so every reader has to divide;
/// keep the division here, behind a name, so the ruler changes in one place.
pub fn estimate_from_chars(chars: i64) -> i64 {
    chars / 4
}

/// Everything in the prompt that this daemon did not write, as an estimate: the CLI's own.
///
/// `None` if either side is unknown: a run that reported no usage (the local model reports none)
/// has no total to subtract from, and a run launched before `runs.authored_prompt_chars` existed
/// recorded nothing to subtract. Answering `0` would claim the CLI-side prompt was empty — as in
/// `token_efficiency::Measures`, a run that reported nothing must not read back as measured zero.
///
/// **Clamped at zero, and the clamp is expected to fire.** Four characters to the token overshoots
/// on dense text (JSON schemas), so on a small run the authored estimate can exceed the whole
/// reported prompt. That is slack in our ruler, and a negative residual would read as the CLI
/// under-reporting.
///
/// This must never become a split of the residual (CLI system prompt, built-in tool definitions,
/// CLAUDE.md, the conversation): see the module header.
pub fn residual_estimate(total_prompt_tokens: Option<i64>, authored: Option<i64>) -> Option<i64> {
    let total = total_prompt_tokens?;
    let authored = authored?;
    Some(total.saturating_sub(authored).max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_authored_pieces_add_up_and_the_estimate_is_a_quarter_of_them() {
        let authored = AuthoredPrompt {
            schema_chars: 40_000,
            system_prompt_chars: 800,
            agents_chars: 1_200,
            prompt_chars: 2_000,
        };

        assert_eq!(authored.total_chars(), 44_000);
        assert_eq!(authored.total_estimate(), 11_000);
    }

    /// The point of the `Option` on both sides: a run answered by the local model reports no usage,
    /// and a residual of zero there would say the model read nothing but us.
    #[test]
    fn a_run_that_reported_no_tokens_has_no_residual_rather_than_a_large_one() {
        assert_eq!(residual_estimate(None, Some(11_000)), None);
        assert_eq!(residual_estimate(Some(50_000), None), None);
        assert_eq!(residual_estimate(None, None), None);
        assert_eq!(residual_estimate(Some(50_000), Some(11_000)), Some(39_000));
    }

    /// Chars/4 overshoots on schema JSON, so this is reachable on any small run with the full tool
    /// surface. Zero, never a negative.
    #[test]
    fn an_estimate_that_overshoots_the_report_is_no_residual_and_never_a_negative_one() {
        assert_eq!(residual_estimate(Some(9_000), Some(11_000)), Some(0));
        assert_eq!(residual_estimate(Some(0), Some(11_000)), Some(0));
    }

    /// The saturating adds are not decoration: a wrap would show the largest prompt as the smallest.
    #[test]
    fn a_total_that_could_not_be_added_saturates_instead_of_wrapping() {
        let absurd = AuthoredPrompt {
            schema_chars: usize::MAX,
            system_prompt_chars: usize::MAX,
            agents_chars: 0,
            prompt_chars: 0,
        };

        assert_eq!(absurd.total_chars(), usize::MAX);
    }
}
