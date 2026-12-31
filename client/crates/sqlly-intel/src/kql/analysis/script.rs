//! Every pipeline of a script with its scopes, analysed once per text and schema.

use super::*;

/// Every pipeline in the script with the scope into each of its stages:
/// top-level tabular statements and `let` bodies (nested groups are left to
/// the caret-driven paths). Used by the lint and by hover.
pub struct PipelineScopes {
    pub stages: Vec<StageSpan>,
    pub scopes: Vec<Scope>,
}

/// [`all_pipelines`]' result: every pipeline, plus the names the script
/// binds. A name lasts until its query ends.
pub struct ScriptAnalysis {
    pub pipelines: Vec<PipelineScopes>,
    /// The names of all queries together, for messages about names.
    pub lets: HashMap<String, LetBinding>,
    /// The names of each query ([`StatementSpan::query`] is the index).
    pub query_lets: Vec<HashMap<String, LetBinding>>,
}

/// Text hash, text length and schema stamp an analysis was made for, with it.
pub(super) type CachedAnalysis = (u64, usize, u64, Rc<ScriptAnalysis>);

thread_local! {
    /// The last script analysed on this thread and what it was analysed
    /// against. The lint, the case hints, hover and the error fixes ask about
    /// the same buffer and schema back to back.
    static ANALYSIS: RefCell<Option<CachedAnalysis>> = const { RefCell::new(None) };
}

pub fn all_pipelines(text: &str, schema: &KqlSchema) -> Rc<ScriptAnalysis> {
    let key = (text_hash(text), text.len(), schema.stamp());
    if let Some(hit) = ANALYSIS.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(hash, len, stamp, _)| (*hash, *len, *stamp) == key)
            .map(|(_, _, _, analysis)| analysis.clone())
    }) {
        return hit;
    }
    let analysis = Rc::new(analyse_script(text, schema));
    ANALYSIS.with(|c| *c.borrow_mut() = Some((key.0, key.1, key.2, analysis.clone())));
    analysis
}

pub(super) fn analyse_script(text: &str, schema: &KqlSchema) -> ScriptAnalysis {
    let parsed = parsed(text);
    let mut env = Env::new(text, &parsed, schema);
    let mut out = Vec::new();
    let queries = parsed.statements.last().map_or(0, |st| st.query + 1);
    let mut query_lets = vec![HashMap::new(); queries];
    let mut query = 0;
    // Each statement sees the names bound by the statements before it in its
    // query, so every statement is bound once, right after it is analysed.
    for st in parsed.statements.iter() {
        if st.query != query {
            query_lets[query] = std::mem::take(&mut env.lets);
            query = st.query;
        }
        if let Some(pipeline) = statement_pipeline(&env, st) {
            out.push(pipeline);
        }
        bind_statement(&mut env, st);
    }
    if let Some(last) = query_lets.last_mut() {
        *last = env.lets;
    }
    let lets = query_lets
        .iter()
        .flatten()
        .map(|(name, binding)| (name.clone(), binding.clone()))
        .collect();
    ScriptAnalysis {
        pipelines: out,
        lets,
        query_lets,
    }
}

pub(super) fn statement_pipeline(env: &Env<'_>, st: &StatementSpan) -> Option<PipelineScopes> {
    let (first, region_start) = match st.kind {
        StatementKind::Tabular => (st.first, st.region_start),
        StatementKind::Let => {
            let (_, after) = env.name_at(st.first + 1, st.last)?;
            if !env.is_op(after, "=") || after + 1 >= st.last {
                return None;
            }
            (after + 1, env.toks[after].end)
        }
        _ => return None,
    };
    let stages = split_pipeline(env, first, st.last, region_start, st.region_end);
    let scopes = pipeline_scopes(env, &stages, stages.len() - 1, None, 0);
    Some(PipelineScopes { stages, scopes })
}
