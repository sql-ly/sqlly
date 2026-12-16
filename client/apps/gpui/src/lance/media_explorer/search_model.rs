//! Pure state for the remote-media policy, model-driven media search and the
//! audio/video timing columns. The checks themselves live in
//! `sqlly_services::media_lab`; this module turns form text into their
//! inputs and their outcomes into display keys. Nothing here touches GPUI.

use sqlly_lance::DistanceMetric;
use sqlly_retrieval::CorpusEmbeddingRef;
use sqlly_services::media_lab::{
    InputModality, MAX_MULTIMODAL_K, MAX_REMOTE_ALLOWLIST, MediaLabError,
    MultimodalModelDeclaration, MultimodalQuery, MultimodalSearchRequest, RemoteBlockReason,
    RemoteMediaPolicy, TemporalMediaRequest, TemporalValue, check_multimodal_compatibility,
    check_remote_media_url,
};

/// Remote fetching stays off until the user turns it on for this gallery
/// and names the hosts it may reach.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemotePolicyDraft {
    pub allow_fetch: bool,
    /// Hosts separated by commas, spaces or new lines.
    pub hosts: String,
}

impl RemotePolicyDraft {
    pub fn hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = Vec::new();
        for host in self
            .hosts
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(|host| host.trim().to_ascii_lowercase())
            .filter(|host| !host.is_empty())
        {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
        hosts
    }

    /// The policy, or the backend's validation message for a bad entry.
    pub fn policy(&self) -> Result<RemoteMediaPolicy, String> {
        let policy = RemoteMediaPolicy {
            allow_fetch: self.allow_fetch,
            allowed_hosts: self.hosts(),
            ..RemoteMediaPolicy::default()
        };
        if policy.allowed_hosts.len() > MAX_REMOTE_ALLOWLIST {
            return Err(format!(
                "at most {MAX_REMOTE_ALLOWLIST} allowlisted hosts are allowed"
            ));
        }
        policy.validate()?;
        Ok(policy)
    }
}

/// Why a remote URL would not be fetched under `policy`, from the static
/// checks alone (no network). `None` means it passes them; DNS and the
/// address checks still run at fetch time.
pub fn remote_block(raw: &str, policy: &RemoteMediaPolicy) -> Option<RemoteBlockReason> {
    check_remote_media_url(raw, policy).err()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchValidation {
    NoEncoder,
    VectorColumn,
    IdColumn,
    QueryText,
    QueryImage,
    TopK,
}

/// The model-search form. The query is text unless an image file was
/// chosen; the image wins until it is cleared.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SearchForm {
    pub text: String,
    pub top_k: String,
    pub image: Option<(String, Vec<u8>)>,
    pub network_opt_in: bool,
}

impl SearchForm {
    pub fn new() -> Self {
        Self {
            top_k: "12".into(),
            ..Self::default()
        }
    }

    pub fn query(&self) -> Result<MultimodalQuery, SearchValidation> {
        if let Some((_, bytes)) = &self.image {
            if bytes.is_empty() {
                return Err(SearchValidation::QueryImage);
            }
            return Ok(MultimodalQuery::Image(bytes.clone()));
        }
        let text = self.text.trim();
        if text.is_empty() {
            return Err(SearchValidation::QueryText);
        }
        Ok(MultimodalQuery::Text(text.to_owned()))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn request(
        &self,
        table: &str,
        version: Option<u64>,
        vector_column: Option<&str>,
        id_column: Option<&str>,
        corpus: CorpusEmbeddingRef,
        metric: DistanceMetric,
        filter: Option<String>,
    ) -> Result<MultimodalSearchRequest, SearchValidation> {
        let vector_column = vector_column.ok_or(SearchValidation::VectorColumn)?;
        let id_column = id_column.ok_or(SearchValidation::IdColumn)?;
        let k = crate::lance::view_support::parse_bounded_usize(&self.top_k, 1, MAX_MULTIMODAL_K)
            .ok_or(SearchValidation::TopK)?;
        Ok(MultimodalSearchRequest {
            table: table.to_owned(),
            version,
            vector_column: vector_column.to_owned(),
            id_column: id_column.to_owned(),
            corpus,
            query: self.query()?,
            k,
            metric,
            filter,
            network_inference_opt_in: self.network_opt_in,
        })
    }
}

/// Every compatibility refusal, in the backend's own words, before any
/// encoding. `Ok` still needs the search to pass the same check again.
pub fn compatibility_error(
    declaration: &MultimodalModelDeclaration,
    corpus: &CorpusEmbeddingRef,
    modality: InputModality,
    column_dimensions: usize,
    network_opt_in: bool,
) -> Option<String> {
    check_multimodal_compatibility(
        declaration,
        corpus,
        modality,
        column_dimensions,
        network_opt_in,
    )
    .err()
    .map(|error| match error {
        MediaLabError::InvalidInput(message) => message,
        other => other.to_string(),
    })
}

/// Numeric seconds columns chosen for segment start, end and duration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TemporalForm {
    pub start: Option<String>,
    pub end: Option<String>,
    pub duration: Option<String>,
}

impl TemporalForm {
    pub fn is_empty(&self) -> bool {
        self.start.is_none() && self.end.is_none() && self.duration.is_none()
    }

    pub fn request(
        &self,
        table: &str,
        version: Option<u64>,
        id_column: &str,
        limit: usize,
        offset: usize,
    ) -> TemporalMediaRequest {
        TemporalMediaRequest {
            table: table.to_owned(),
            version,
            id_column: id_column.to_owned(),
            segment_start_column: self.start.clone(),
            segment_end_column: self.end.clone(),
            duration_column: self.duration.clone(),
            limit,
            offset,
        }
    }
}

/// Where a timing value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemporalSource {
    Column,
    Derived,
    Unavailable,
}

/// `(seconds text, source, detail)` for one timing cell: the column name,
/// the calculation, or why the value is unavailable.
pub fn temporal_cell(value: &TemporalValue) -> (String, TemporalSource, String) {
    match value {
        TemporalValue::FromColumn { column, seconds } => (
            format!("{seconds:.3}"),
            TemporalSource::Column,
            column.clone(),
        ),
        TemporalValue::Derived { seconds, from } => (
            format!("{seconds:.3}"),
            TemporalSource::Derived,
            format!("{} - {}", from[1], from[0]),
        ),
        TemporalValue::Unavailable { reason } => {
            (String::new(), TemporalSource::Unavailable, reason.clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{EmbeddingSpaceId, Modality, ModelId, ModelRef, VectorNormalization};
    use sqlly_services::media_lab::ModelLocality;

    use super::*;

    #[test]
    fn remote_policy_is_off_by_default_and_normalizes_hosts() {
        let mut draft = RemotePolicyDraft::default();
        let policy = draft.policy().unwrap();
        assert!(!policy.allow_fetch);
        assert_eq!(
            remote_block("https://cdn.example.com/a.png", &policy),
            Some(RemoteBlockReason::FetchDisabled)
        );
        draft.allow_fetch = true;
        draft.hosts = "CDN.example.com, *.images.example.org\nCDN.example.com".into();
        let policy = draft.policy().unwrap();
        assert_eq!(
            policy.allowed_hosts,
            ["cdn.example.com", "*.images.example.org"]
        );
        assert_eq!(remote_block("https://cdn.example.com/a.png", &policy), None);
        assert!(matches!(
            remote_block("https://other.example.com/a.png", &policy),
            Some(RemoteBlockReason::HostNotAllowlisted { .. })
        ));
        assert!(matches!(
            remote_block("http://cdn.example.com/a.png", &policy),
            Some(RemoteBlockReason::SchemeNotAllowed { .. })
        ));
        assert_eq!(
            remote_block("https://user:pw@cdn.example.com/a.png", &policy),
            Some(RemoteBlockReason::CredentialsInUrl)
        );
        draft.hosts = "not a host/".into();
        assert!(draft.policy().is_err());
    }

    fn model(space: &str, modality: Modality) -> ModelRef {
        ModelRef::new(
            ModelId::from("m:1"),
            "fixture",
            "m",
            "1",
            modality,
            4,
            VectorNormalization::L2,
            EmbeddingSpaceId::from(space),
        )
    }

    #[test]
    fn compatibility_refusals_are_reported_before_any_encoding() {
        let corpus = CorpusEmbeddingRef::new(model("clip", Modality::Image), "corpus");
        let declaration = MultimodalModelDeclaration {
            model: model("clip", Modality::Multimodal),
            accepts: [InputModality::Text].into_iter().collect(),
            locality: ModelLocality::InProcess,
        };
        assert_eq!(
            compatibility_error(&declaration, &corpus, InputModality::Text, 4, false),
            None
        );
        assert!(
            compatibility_error(&declaration, &corpus, InputModality::Image, 4, false).is_some()
        );
        assert!(
            compatibility_error(&declaration, &corpus, InputModality::Text, 8, false)
                .unwrap()
                .contains("dimension")
        );
        let other = CorpusEmbeddingRef::new(model("other", Modality::Image), "corpus");
        assert!(
            compatibility_error(&declaration, &other, InputModality::Text, 4, false)
                .unwrap()
                .contains("equal dimensions do not make vectors comparable")
        );
        let local = MultimodalModelDeclaration {
            locality: ModelLocality::LocalService,
            ..declaration.clone()
        };
        assert_eq!(
            compatibility_error(&local, &corpus, InputModality::Text, 4, false),
            None,
            "a loopback server needs no network opt-in"
        );
        let remote = MultimodalModelDeclaration {
            locality: ModelLocality::RemoteService,
            ..declaration
        };
        assert!(compatibility_error(&remote, &corpus, InputModality::Text, 4, false).is_some());
        assert_eq!(
            compatibility_error(&remote, &corpus, InputModality::Text, 4, true),
            None
        );
    }

    #[test]
    fn search_form_prefers_an_image_and_bounds_k() {
        let corpus = CorpusEmbeddingRef::new(model("clip", Modality::Image), "corpus");
        let mut form = SearchForm::new();
        let request = |form: &SearchForm| {
            form.request(
                "items",
                None,
                Some("vector"),
                Some("id"),
                corpus.clone(),
                DistanceMetric::Cosine,
                None,
            )
        };
        assert_eq!(request(&form).err(), Some(SearchValidation::QueryText));
        form.text = " red sneaker ".into();
        let built = request(&form).unwrap();
        assert_eq!(built.query, MultimodalQuery::Text("red sneaker".into()));
        assert_eq!(built.k, 12);
        assert!(!built.network_inference_opt_in);
        form.image = Some(("a.png".into(), vec![1, 2, 3]));
        assert_eq!(
            request(&form).unwrap().query.modality(),
            InputModality::Image
        );
        form.top_k = "0".into();
        assert_eq!(request(&form).err(), Some(SearchValidation::TopK));
        assert_eq!(
            form.request(
                "items",
                None,
                None,
                Some("id"),
                corpus,
                DistanceMetric::L2,
                None
            )
            .err(),
            Some(SearchValidation::VectorColumn)
        );
    }

    #[test]
    fn temporal_cells_name_where_each_value_came_from() {
        let (value, key, detail) = temporal_cell(&TemporalValue::FromColumn {
            column: "start_s".into(),
            seconds: 1.5,
        });
        assert_eq!(
            (value.as_str(), key, detail.as_str()),
            ("1.500", TemporalSource::Column, "start_s")
        );
        let (_, key, detail) = temporal_cell(&TemporalValue::Derived {
            seconds: 2.0,
            from: ["start_s".into(), "end_s".into()],
        });
        assert_eq!(key, TemporalSource::Derived);
        assert_eq!(detail, "end_s - start_s");
        let (value, key, _) = temporal_cell(&TemporalValue::Unavailable {
            reason: "no column".into(),
        });
        assert!(value.is_empty());
        assert_eq!(key, TemporalSource::Unavailable);
        let form = TemporalForm::default();
        assert!(form.is_empty());
        let request = form.request("clips", Some(3), "id", 64, 0);
        assert_eq!(request.segment_start_column, None);
        assert_eq!(request.version, Some(3));
    }
}
