//! What Fabric's AI features use from a capacity, estimated from the rates
//! Microsoft publishes. The bill comes from the Capacity Metrics app; these
//! figures only say what to expect.

use crate::capacity::price::CuPrice;

/// When the rates below were read from the pages named in [`Rate::source`].
pub const RATES_READ_ON: &str = "2026-12-27";
/// Tokens in 1,000 English words, by Microsoft's rule of thumb that 1,000
/// tokens are about 750 words.
const TOKENS_PER_WORD: f64 = 1_000.0 / 750.0;
/// Background work is spread over this long when Fabric checks for overload.
pub const SMOOTHING_HOURS: f64 = 24.0;

const COPILOT_SOURCE: &str =
    "https://learn.microsoft.com/en-us/fabric/fundamentals/copilot-fabric-consumption";
const AGENT_SOURCE: &str =
    "https://learn.microsoft.com/en-us/fabric/fundamentals/data-agent-consumption";
const FUNCTIONS_SOURCE: &str =
    "https://learn.microsoft.com/en-us/fabric/data-science/ai-functions/billing";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AiFeature {
    Copilot,
    DataAgent,
    /// AI functions with gpt-5-mini, the default in notebooks.
    FunctionsMini,
    /// AI functions with gpt-5.1.
    FunctionsLarge,
    /// AI function embeddings with text-embedding-ada-002.
    Embeddings,
}

/// CU seconds per 1,000 tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rate {
    pub input: f64,
    pub cached_input: f64,
    pub output: f64,
    pub source: &'static str,
    /// The operation name to look for in the Capacity Metrics app.
    pub operation: &'static str,
}

impl AiFeature {
    pub const ALL: [AiFeature; 5] = [
        Self::Copilot,
        Self::DataAgent,
        Self::FunctionsMini,
        Self::FunctionsLarge,
        Self::Embeddings,
    ];

    /// Stable name for the CLI and JSON output.
    pub fn id(self) -> &'static str {
        match self {
            Self::Copilot => "copilot",
            Self::DataAgent => "data-agent",
            Self::FunctionsMini => "ai-functions-gpt-5-mini",
            Self::FunctionsLarge => "ai-functions-gpt-5.1",
            Self::Embeddings => "ai-functions-embedding",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.id() == id)
    }

    pub fn rate(self) -> Rate {
        let (input, cached_input, output, source, operation) = match self {
            Self::Copilot => (100.0, 10.0, 400.0, COPILOT_SOURCE, "Copilot in Fabric"),
            Self::DataAgent => (100.0, 10.0, 400.0, AGENT_SOURCE, "AI Query"),
            Self::FunctionsMini => (8.40, 0.84, 67.23, FUNCTIONS_SOURCE, "AI Functions"),
            Self::FunctionsLarge => (42.02, 4.20, 336.13, FUNCTIONS_SOURCE, "AI Functions"),
            Self::Embeddings => (3.36, 3.36, 0.0, FUNCTIONS_SOURCE, "AI Functions"),
        };
        Rate {
            input,
            cached_input,
            output,
            source,
            operation,
        }
    }

    /// Whether the work also runs queries that are billed on their own.
    pub fn runs_billed_queries(self) -> bool {
        !matches!(self, Self::Copilot)
    }
}

/// Tokens of one request and how many requests there are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: u64,
    /// Part of `input_tokens` the service had cached.
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub requests: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    pub cu_seconds: f64,
    /// CUs the work adds while it is spread over 24 hours.
    pub smoothed_cu: f64,
    /// Share of the capacity over those 24 hours, when its size is known.
    pub capacity_share: Option<f64>,
    /// List-price value and currency, when a price is known.
    pub amount: Option<(f64, String)>,
}

pub fn estimate(
    feature: AiFeature,
    usage: Usage,
    capacity_cu: Option<f64>,
    price: Option<&CuPrice>,
) -> Estimate {
    let rate = feature.rate();
    let cached = usage.cached_tokens.min(usage.input_tokens);
    let fresh = usage.input_tokens - cached;
    let per_request = (fresh as f64 * rate.input
        + cached as f64 * rate.cached_input
        + usage.output_tokens as f64 * rate.output)
        / 1_000.0;
    let cu_seconds = per_request * usage.requests as f64;
    let smoothed_cu = cu_seconds / (SMOOTHING_HOURS * 3_600.0);
    Estimate {
        cu_seconds,
        smoothed_cu,
        capacity_share: capacity_cu
            .filter(|cu| *cu > 0.0)
            .map(|cu| smoothed_cu / cu),
        amount: price.map(|p| (p.amount_for_cu_seconds(cu_seconds), p.currency.clone())),
    }
}

/// Rough token count of a text by the published words rule.
pub fn estimate_tokens(text: &str) -> u64 {
    (text.split_whitespace().count() as f64 * TOKENS_PER_WORD).ceil() as u64
}

/// Fabric's T-SQL AI functions (preview).
/// <https://learn.microsoft.com/en-us/fabric/data-warehouse/ai-functions>
const TSQL_FUNCTIONS: [&str; 7] = [
    "AI_ANALYZE_SENTIMENT",
    "AI_CLASSIFY",
    "AI_EXTRACT",
    "AI_SUMMARIZE",
    "AI_GENERATE_RESPONSE",
    "AI_TRANSLATE",
    "AI_FIX_GRAMMAR",
];

/// AI functions called in a T-SQL text, with how many times each is written.
/// Each runs once per row it is given. Comments, strings and quoted names do
/// not count.
pub fn ai_functions_in(sql: &str) -> Vec<(&'static str, usize)> {
    let code = code_only(sql);
    TSQL_FUNCTIONS
        .into_iter()
        .filter_map(|name| {
            let calls = code
                .match_indices(name)
                .filter(|(at, _)| {
                    let before = code[..*at].chars().next_back();
                    before.is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '_' | '@' | '#')))
                        && code[at + name.len()..].trim_start().starts_with('(')
                })
                .count();
            (calls > 0).then_some((name, calls))
        })
        .collect()
}

/// `sql` in upper case with comments, strings and quoted names blanked out.
fn code_only(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut chars = sql.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' | '"' | '[' => {
                let end = if c == '[' { ']' } else { c };
                while let Some(d) = chars.next() {
                    if d == end && chars.next_if_eq(&end).is_none() {
                        break;
                    }
                }
                // Not a space: `[x](…)` must not join what surrounds it.
                out.push('\u{1}');
            }
            '-' if chars.next_if_eq(&'-').is_some() => {
                for d in chars.by_ref() {
                    if d == '\n' {
                        break;
                    }
                }
                out.push(' ');
            }
            '/' if chars.next_if_eq(&'*').is_some() => {
                let mut depth = 1;
                while depth > 0
                    && let Some(d) = chars.next()
                {
                    if d == '*' && chars.next_if_eq(&'/').is_some() {
                        depth -= 1;
                    } else if d == '/' && chars.next_if_eq(&'*').is_some() {
                        depth += 1;
                    }
                }
                out.push(' ');
            }
            _ => out.push(c.to_ascii_uppercase()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capacity::price::PriceSource;

    fn usage(input: u64, cached: u64, output: u64, requests: u64) -> Usage {
        Usage {
            input_tokens: input,
            cached_tokens: cached,
            output_tokens: output,
            requests,
        }
    }

    #[test]
    fn the_documented_copilot_example_adds_up() {
        // 2,000 input and 500 output tokens are 400 CU seconds.
        let e = estimate(AiFeature::Copilot, usage(2_000, 0, 500, 1), None, None);
        assert!((e.cu_seconds - 400.0).abs() < 1e-9);
        assert_eq!((e.capacity_share, e.amount), (None, None));
    }

    #[test]
    fn cached_tokens_are_part_of_the_input() {
        let e = estimate(AiFeature::DataAgent, usage(1_000, 400, 0, 1), None, None);
        assert!((e.cu_seconds - 64.0).abs() < 1e-9);
        // More cached than sent cannot make the estimate negative.
        let e = estimate(AiFeature::DataAgent, usage(1_000, 9_000, 0, 1), None, None);
        assert!((e.cu_seconds - 10.0).abs() < 1e-9);
    }

    #[test]
    fn money_and_share_follow_the_price_and_size_given() {
        let price = CuPrice {
            per_cu_hour: 0.18,
            currency: "USD".into(),
            region: "eastus2".into(),
            source: PriceSource::Entered,
        };
        let e = estimate(
            AiFeature::Copilot,
            usage(2_000, 0, 500, 9),
            Some(2.0),
            Some(&price),
        );
        let (amount, currency) = e.amount.unwrap();
        assert!((amount - 0.18).abs() < 1e-9);
        assert_eq!(currency, "USD");
        assert!((e.capacity_share.unwrap() - 3_600.0 / 86_400.0 / 2.0).abs() < 1e-12);
    }

    #[test]
    fn ids_round_trip() {
        for f in AiFeature::ALL {
            assert_eq!(AiFeature::from_id(f.id()), Some(f));
        }
    }

    #[test]
    fn only_real_calls_count() {
        let sql = "SELECT ai_summarize(note), AI_SUMMARIZE (x), 'AI_CLASSIFY(1)', [AI_EXTRACT](1), my_AI_TRANSLATE(1) -- AI_CLASSIFY(2)\n/* AI_FIX_GRAMMAR( /* */ AI_EXTRACT(1) */ FROM t WHERE ai_classify = 1";
        assert_eq!(ai_functions_in(sql), [("AI_SUMMARIZE", 2)]);
    }

    #[test]
    fn words_become_tokens() {
        assert_eq!(estimate_tokens("one two three"), 4);
        assert_eq!(estimate_tokens(""), 0);
    }
}
