//! KQL that calls an AI model billed per call. A timer must never repeat
//! such a query on its own.

use super::lexer::lex;
use super::reading::called_at;

/// Plugins that send rows to an Azure OpenAI model.
const PAID_MODEL_PLUGINS: &[&str] = &[
    "ai_chat_completion",
    "ai_chat_completion_prompt",
    "ai_embed_text",
    "ai_embeddings",
];

/// The first such plugin called in `kql`. One hidden inside a stored function
/// cannot be seen from the text. A quoted name (`['ai_embeddings'](…)`)
/// counts too: Microsoft does not document whether the service takes one.
pub fn paid_model_call(kql: &str) -> Option<&'static str> {
    let tokens: Vec<_> = lex(kql)
        .into_iter()
        .filter(|token| !token.kind.is_trivia())
        .collect();
    (0..tokens.len()).find_map(|at| {
        let name = called_at(kql, &tokens, at)?;
        PAID_MODEL_PLUGINS
            .iter()
            .copied()
            .find(|plugin| plugin.eq_ignore_ascii_case(&name))
    })
}

#[cfg(test)]
mod tests {
    use super::paid_model_call;

    #[test]
    fn finds_calls_and_ignores_mentions() {
        for (kql, plugin) in [
            ("T | evaluate ai_embeddings(Text, 'm')", "ai_embeddings"),
            (
                "T | evaluate hint.distribution = per_node AI_Chat_Completion (C, 'm')",
                "ai_chat_completion",
            ),
            (
                "let f = () { T | evaluate ai_embed_text(A, 'm') }; f()",
                "ai_embed_text",
            ),
            ("T | evaluate ['ai_embeddings'](Text, 'm')", "ai_embeddings"),
            (
                "T | evaluate [ @\"AI_Embed_Text\" ] // c\n (Text, 'm')",
                "ai_embed_text",
            ),
            (
                "T | evaluate ['ai\\u005fembeddings'](Text, 'm')",
                "ai_embeddings",
            ),
            ("T | evaluate ['ai_' 'embed_text'](A, 'm')", "ai_embed_text"),
            (
                "T | take 1 //\r| evaluate ai_embed_text(A, 'm')",
                "ai_embed_text",
            ),
        ] {
            assert_eq!(paid_model_call(kql), Some(plugin), "{kql}");
        }
        for kql in [
            "T | where Note has 'ai_embeddings('",
            "T // | evaluate ai_embeddings(Text, 'm')",
            "T | project ai_embeddings",
            "T | project ['ai_embeddings']",
            "T | where a in ('ai_embeddings') and (b)",
            "",
        ] {
            assert_eq!(paid_model_call(kql), None, "{kql}");
        }
    }
}
