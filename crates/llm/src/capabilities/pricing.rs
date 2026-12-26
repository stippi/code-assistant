//! Token prices the user configured for a model (`pricing` in its
//! `model-selection.json` entry, see
//! [`crate::provider_config::ModelConfig::pricing`]), for the cost overview
//! of requests whose provider reports no cost. USD per million tokens.

use crate::Usage;
use serde::{Deserialize, Serialize};

const PER_MILLION: f64 = 1_000_000.0;

/// USD per million tokens of each kind a request reports.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TokenRates {
    /// Uncached input.
    pub input: f64,
    pub output: f64,
    /// Input read from the prompt cache; the input price when the
    /// provider does not discount it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read: Option<f64>,
    /// Input written to the prompt cache; the input price when the
    /// provider does not charge extra for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<f64>,
}

impl TokenRates {
    /// The cost of each kind of token: uncached input, output, cache
    /// reads, cache writes.
    fn costs(&self, usage: &Usage) -> [f64; 4] {
        let tokens = |count: u32, rate: f64| f64::from(count) * rate / PER_MILLION;
        [
            tokens(usage.input_tokens, self.input),
            tokens(usage.output_tokens, self.output),
            tokens(
                usage.cache_read_input_tokens,
                self.cache_read.unwrap_or(self.input),
            ),
            tokens(
                usage.cache_creation_input_tokens,
                self.cache_write.unwrap_or(self.input),
            ),
        ]
    }
}

/// Higher rates for requests whose prompt is longer than a threshold, as
/// some models charge (each request is priced on its own).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LongPromptRates {
    /// The rates apply to prompts of more than this many tokens: uncached
    /// input, cache reads and cache writes together.
    pub above_tokens: u32,
    #[serde(flatten)]
    pub rates: TokenRates,
}

/// What a model's tokens cost.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pricing {
    #[serde(flatten)]
    pub rates: TokenRates,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_prompt: Option<LongPromptRates>,
}

impl Pricing {
    /// Prices without cache discounts or long-prompt rates.
    pub fn flat(input: f64, output: f64) -> Self {
        Self {
            rates: TokenRates {
                input,
                output,
                cache_read: None,
                cache_write: None,
            },
            long_prompt: None,
        }
    }

    /// The rates a request with this usage is billed at.
    pub fn rates_for(&self, usage: &Usage) -> &TokenRates {
        let prompt = u64::from(usage.input_tokens)
            + u64::from(usage.cache_read_input_tokens)
            + u64::from(usage.cache_creation_input_tokens);
        match &self.long_prompt {
            Some(long) if prompt > u64::from(long.above_tokens) => &long.rates,
            _ => &self.rates,
        }
    }

    /// The cost of one request in USD.
    pub fn cost(&self, usage: &Usage) -> f64 {
        self.costs_by_kind(usage).iter().sum()
    }

    /// The cost of one request in USD per kind of token: uncached input,
    /// output, cache reads, cache writes.
    pub fn costs_by_kind(&self, usage: &Usage) -> [f64; 4] {
        self.rates_for(usage).costs(usage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u32, output: u32, cache_read: u32, cache_write: u32) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_creation_input_tokens: cache_write,
            cache_read_input_tokens: cache_read,
            cost: None,
        }
    }

    fn sonnet() -> Pricing {
        Pricing {
            rates: TokenRates {
                input: 3.0,
                output: 15.0,
                cache_read: Some(0.3),
                cache_write: Some(3.75),
            },
            long_prompt: None,
        }
    }

    #[test]
    fn every_kind_of_token_has_its_price() {
        let cost = sonnet().cost(&usage(1_000_000, 100_000, 2_000_000, 400_000));
        // 3.00 input + 1.50 output + 0.60 cache reads + 1.50 cache writes
        assert!((cost - 6.6).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn the_cost_splits_by_kind_of_token() {
        let costs = sonnet().costs_by_kind(&usage(1_000_000, 100_000, 2_000_000, 400_000));
        let expected = [3.0, 1.5, 0.6, 1.5];
        for (cost, expected) in costs.iter().zip(expected) {
            assert!((cost - expected).abs() < 1e-9, "{costs:?}");
        }
    }

    #[test]
    fn cache_tokens_without_their_own_price_cost_like_input() {
        let cost = Pricing::flat(2.0, 10.0).cost(&usage(500_000, 0, 250_000, 250_000));
        assert!((cost - 2.0).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn long_prompts_pay_the_higher_rates() {
        let pricing = Pricing {
            long_prompt: Some(LongPromptRates {
                above_tokens: 100_000,
                rates: TokenRates {
                    input: 6.0,
                    output: 30.0,
                    cache_read: Some(0.6),
                    cache_write: None,
                },
            }),
            ..sonnet()
        };
        // 100k prompt tokens in all: still the base rates.
        let short = usage(40_000, 1_000, 60_000, 0);
        assert_eq!(pricing.rates_for(&short).input, 3.0);
        // Cache reads count towards the prompt length.
        let long = usage(40_000, 1_000, 60_001, 0);
        assert_eq!(pricing.rates_for(&long).input, 6.0);
        let cost = pricing.cost(&usage(200_000, 10_000, 0, 100_000));
        // 1.20 input + 0.30 output + 0.60 cache writes at the input rate
        assert!((cost - 2.1).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn reads_the_configured_notation() {
        let pricing: Pricing = serde_json::from_str(
            r#"{ "input": 2, "output": 10, "cache_read": 0.1,
                 "long_prompt": { "above_tokens": 272000, "input": 4, "output": 15 } }"#,
        )
        .unwrap();
        assert_eq!(pricing.rates.cache_read, Some(0.1));
        assert_eq!(pricing.long_prompt.unwrap().above_tokens, 272_000);
        let round_trip: Pricing =
            serde_json::from_value(serde_json::to_value(pricing).unwrap()).unwrap();
        assert_eq!(round_trip, pricing);
    }
}
