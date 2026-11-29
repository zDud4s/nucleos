//! What one run cost, priced from its tokens against the model price table (`ModelPrice`).
//! Pure functions: no SQL, no clock. Lives here, not in `analytics`, so the engine adapters in
//! this crate can price a run.

use super::{ModelPrice, ModelsConfig};
use crate::execution::runner::RunUsage;

/// What one run cost, priced from its tokens against `price` (USD per million tokens).
///
/// `input_includes_cache` says what the engine's `input_tokens` means. Claude's excludes cached
/// tokens (pass `false`); Codex's INCLUDES them (pass `true`), so the fresh input billed at the full
/// input rate is `input - cache_read`, saturating. Codex reports no cache writes and no turn count:
/// those stay `None` and cost nothing here, which is the tool's silence and not a free write.
///
/// `None` when no token count is known at all, and when any kind of token present (`> 0`) has no
/// rate in the table: an unpriced run is unknown, never zero.
pub fn cost_from_usage(
    price: &ModelPrice,
    usage: &RunUsage,
    input_includes_cache: bool,
) -> Option<f64> {
    let count = |tokens: Option<i64>| tokens.map(|n| n.max(0) as u64);
    let (input, output) = (count(usage.input_tokens), count(usage.output_tokens));
    let (read, write) = (
        count(usage.cache_read_tokens),
        count(usage.cache_creation_tokens),
    );
    if input.is_none() && output.is_none() && read.is_none() && write.is_none() {
        return None;
    }
    let (read, write) = (read.unwrap_or(0), write.unwrap_or(0));
    let fresh = match input.unwrap_or(0) {
        total if input_includes_cache => total.saturating_sub(read),
        total => total,
    };
    let rates = price.rates_for(fresh + read + write, false, false);
    let mut usd = 0.0;
    for (tokens, rate) in [
        (fresh, rates.input),
        (read, rates.cache_read),
        (write, rates.cache_write),
        (output.unwrap_or(0), rates.output),
    ] {
        if tokens > 0 {
            usd += tokens as f64 * rate?;
        }
    }
    Some(usd / 1_000_000.0)
}

/// [`cost_from_usage`] for the run's model, looked up in the price table. No model, or one the table
/// does not know, is `None`.
pub fn price_outcome(
    models: &ModelsConfig,
    model: Option<&str>,
    engine_is_codex: bool,
    usage: &RunUsage,
) -> Option<f64> {
    cost_from_usage(models.price_of(model?)?, usage, engine_is_codex)
}

/// The cost a run is stored with: the cost the engine's CLI reported when it reports one (Claude),
/// else tokens x table (Codex reports none). The table never overrides a figure the engine gave.
pub fn stored_cost(
    models: &ModelsConfig,
    model: Option<&str>,
    engine_is_codex: bool,
    usage: &RunUsage,
    cli_cost: Option<f64>,
) -> Option<f64> {
    cli_cost.or_else(|| price_outcome(models, model, engine_is_codex, usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priced(model: &str, price: ModelPrice) -> ModelsConfig {
        let mut models = ModelsConfig::default();
        models.model_prices.insert(model.to_owned(), price);
        models
    }

    fn gpt_price() -> ModelPrice {
        ModelPrice {
            input: Some(2.0),
            output: Some(10.0),
            cache_read: Some(0.5),
            ..ModelPrice::default()
        }
    }

    fn usage(input: i64, cached: i64, output: i64) -> RunUsage {
        RunUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(cached),
            ..RunUsage::default()
        }
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn a_gpt_run_is_priced_from_tokens() {
        let models = priced("gpt-5.6-terra", gpt_price());
        // 1M in at $2 + 100k out at $10 per million, no cache.
        let cost = price_outcome(
            &models,
            Some("gpt-5.6-terra"),
            true,
            &usage(1_000_000, 0, 100_000),
        );
        assert!(near(cost.unwrap(), 3.0), "{cost:?}");
    }

    #[test]
    fn cached_input_is_billed_at_the_cached_rate() {
        // Codex input includes the cache: 1M total, 600k cached -> 400k fresh.
        let codex = cost_from_usage(&gpt_price(), &usage(1_000_000, 600_000, 0), true).unwrap();
        assert!(near(codex, 0.4 * 2.0 + 0.6 * 0.5), "{codex}");
        // Claude's input excludes it: 1M fresh plus 600k cached.
        let claude = cost_from_usage(&gpt_price(), &usage(1_000_000, 600_000, 0), false).unwrap();
        assert!(near(claude, 2.0 + 0.6 * 0.5), "{claude}");
        // A cache count above the input saturates rather than going negative.
        let odd = cost_from_usage(&gpt_price(), &usage(100, 200, 0), true).unwrap();
        assert!(odd >= 0.0);
    }

    #[test]
    fn an_unknown_model_has_no_cost() {
        let models = priced("gpt-5.6-terra", gpt_price());
        let tokens = usage(1_000, 0, 1_000);
        assert_eq!(price_outcome(&models, Some("gpt-9"), true, &tokens), None);
        assert_eq!(price_outcome(&models, None, true, &tokens), None);
        // A token kind with no rate is unpriced, not free.
        let no_output = ModelPrice {
            output: None,
            ..gpt_price()
        };
        assert_eq!(cost_from_usage(&no_output, &tokens, true), None);
        assert_eq!(
            cost_from_usage(&gpt_price(), &RunUsage::default(), true),
            None
        );
    }

    #[test]
    fn claude_keeps_its_cli_cost_and_the_table_fills_codex() {
        let models = priced("claude-x", gpt_price());
        let tokens = usage(1_000_000, 0, 0);
        // An engine that reports its own cost keeps it, even when the model is priced.
        let kept = stored_cost(&models, Some("claude-x"), false, &tokens, Some(9.99));
        assert_eq!(kept, Some(9.99));
        // No CLI figure (Codex): the table fills it.
        let filled = stored_cost(&models, Some("claude-x"), true, &tokens, None);
        assert!(near(filled.unwrap(), 2.0), "{filled:?}");
        // Neither a figure nor a price: unknown.
        assert_eq!(
            stored_cost(&models, Some("other"), false, &tokens, None),
            None
        );
        assert_eq!(stored_cost(&models, None, false, &tokens, None), None);
    }
}
