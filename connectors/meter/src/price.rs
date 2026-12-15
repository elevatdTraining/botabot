//! The price table: USD per million tokens, per model, loaded from TOML:
//!
//! ```toml
//! [models."claude-haiku-5-5"]
//! input = 1.0        # uncached input
//! output = 5.0
//! cache_read = 0.1
//! cache_write = 1.25
//! ```
//!
//! Every field is required, so a forgotten cache price can't silently cost 0. A model that isn't
//! in the table has no price: its usage is shown without a cost ([`crate::ModelLine::price_known`]).

use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// One model's prices, USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    /// Uncached input.
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

impl Price {
    /// The cost of a call (or a sum of calls). `input` is the TOTAL input including
    /// `cache_read` and `cache_write`, as the gateway reports it; its uncached part is priced at
    /// `self.input`.
    pub fn cost(&self, input: u64, output: u64, cache_read: u64, cache_write: u64) -> f64 {
        let uncached = input.saturating_sub(cache_read).saturating_sub(cache_write);
        let per_million = |tokens: u64, usd: f64| tokens as f64 * usd / 1_000_000.0;
        per_million(uncached, self.input)
            + per_million(output, self.output)
            + per_million(cache_read, self.cache_read)
            + per_million(cache_write, self.cache_write)
    }
}

/// Prices by model name (exact match).
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prices {
    #[serde(default)]
    models: HashMap<String, Price>,
}

impl Prices {
    /// Parses the TOML table; prices must be finite and not negative.
    pub fn from_toml_str(s: &str) -> Result<Prices> {
        let p: Prices = toml::from_str(s).context("price table")?;
        for (model, price) in &p.models {
            let all = [price.input, price.output, price.cache_read, price.cache_write];
            if all.iter().any(|v| !v.is_finite() || *v < 0.0) {
                bail!("price table: model {model:?} has a negative or non-finite price");
            }
        }
        Ok(p)
    }

    /// Reads and parses the price table at `path`.
    pub fn load(path: &Path) -> Result<Prices> {
        let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        Self::from_toml_str(&s)
    }

    /// The model's prices, if it is in the table.
    pub fn get(&self, model: &str) -> Option<&Price> {
        self.models.get(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_models_table() {
        let p = Prices::from_toml_str(
            "[models.\"claude-haiku-5-5\"]\ninput = 1.0\noutput = 5.0\ncache_read = 0.1\ncache_write = 1.25\n",
        )
        .unwrap();
        let h = p.get("claude-haiku-5-5").unwrap();
        assert_eq!((h.input, h.output, h.cache_read, h.cache_write), (1.0, 5.0, 0.1, 1.25));
        assert!(p.get("other").is_none());
    }

    #[test]
    fn missing_or_unknown_fields_rejected() {
        assert!(Prices::from_toml_str("[models.m]\ninput = 1.0\noutput = 5.0\ncache_read = 0.1\n").is_err());
        assert!(
            Prices::from_toml_str("[models.m]\ninput = 1\noutput = 5\ncache_read = 0\ncache_write = 0\nextra = 1\n")
                .is_err()
        );
        assert!(
            Prices::from_toml_str("[models.m]\ninput = -1.0\noutput = 5\ncache_read = 0\ncache_write = 0\n").is_err()
        );
    }

    #[test]
    fn empty_table_is_valid() {
        assert!(Prices::from_toml_str("").unwrap().get("x").is_none());
    }

    #[test]
    fn cost_splits_uncached_input() {
        let p = Price { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 };
        // total input 4M = 1M uncached + 2M read + 1M write; 1M output.
        let c = p.cost(4_000_000, 1_000_000, 2_000_000, 1_000_000);
        assert!((c - 22.35).abs() < 1e-9, "{c}");
        // A malformed record (cache larger than total) never goes negative.
        assert!(p.cost(10, 0, 20, 0) >= 0.0);
    }
}
