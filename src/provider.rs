//! Provider-neutral release metadata contracts.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::artwork::ArtworkRole;
use crate::Result;

pub(crate) fn trusted_https(url: &reqwest::Url, host_allowed: fn(&str) -> bool) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(host_allowed)
}

pub(crate) fn artwork_redirects(host_allowed: fn(&str) -> bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > 5
            || !trusted_https(attempt.url(), host_allowed)
            || !attempt
                .previous()
                .first()
                .is_some_and(|first| trusted_https(first, host_allowed))
        {
            attempt.stop()
        } else {
            attempt.follow()
        }
    })
}

/// Provider entity families accepted at direct-lookup boundaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum ProviderEntityKind {
    Release,
    ReleaseGroup,
    ReleaseTrack,
    Recording,
    Work,
    Artist,
}

/// A validated, provider- and entity-typed external identifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderEntityId {
    provider: String,
    kind: ProviderEntityKind,
    value: String,
}

impl<'de> Deserialize<'de> for ProviderEntityId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct UncheckedProviderEntityId {
            provider: String,
            kind: ProviderEntityKind,
            value: String,
        }

        let id = UncheckedProviderEntityId::deserialize(deserializer)?;
        Self::new(id.provider, id.kind, id.value).map_err(serde::de::Error::custom)
    }
}

impl ProviderEntityId {
    pub fn new(
        provider: impl Into<String>,
        kind: ProviderEntityKind,
        value: impl Into<String>,
    ) -> Result<Self> {
        let provider = provider.into();
        let value = value.into();
        if provider.trim().is_empty()
            || value.trim().is_empty()
            || provider.chars().any(char::is_control)
            || value.chars().any(char::is_control)
            || provider.len() > 128
            || value.len() > 512
        {
            return Err(crate::Error::Provider(
                "provider IDs must be non-empty, bounded, and control-free".into(),
            ));
        }
        Ok(Self {
            provider,
            kind,
            value,
        })
    }

    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    #[must_use]
    pub const fn kind(&self) -> ProviderEntityKind {
        self.kind
    }

    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseQuery {
    pub artist: String,
    pub album: String,
    pub track_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackQuery {
    pub artist: String,
    pub title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderTrack {
    /// Recording identifier; never a release-track identifier.
    pub external_id: String,
    /// Release-track identifier when the provider models it separately.
    #[serde(default)]
    pub release_track_external_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub number: Option<u32>,
    #[serde(default)]
    pub printed_position: Option<String>,
    pub disc: Option<u32>,
    pub length_ms: Option<u64>,
    #[serde(default)]
    pub is_hidden: bool,
    #[serde(default)]
    pub is_data_track: bool,
    #[serde(default)]
    pub pregap_ms: Option<u64>,
}

/// Exact-edition facts kept distinct from text-search relevance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditionEvidence {
    pub explicit_id: bool,
    pub release_group_external_id: Option<String>,
    pub disambiguation: Option<String>,
    pub country: Option<String>,
    pub date: Option<String>,
    pub status: Option<String>,
    pub packaging: Option<String>,
    pub barcode: Option<String>,
    pub labels_and_catalog_numbers: Vec<(String, Option<String>)>,
    pub media_formats: Vec<String>,
    pub disc_ids: Vec<String>,
    pub source_evidence: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseCandidate {
    pub provider: String,
    pub external_id: String,
    pub title: String,
    pub artist: String,
    pub year: Option<i32>,
    pub provider_score: f64,
    pub tracks: Vec<ProviderTrack>,
    #[serde(default)]
    pub edition: EditionEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFailure {
    pub external_id: Option<String>,
    pub detail: String,
    pub retriable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchPage {
    pub candidates: Vec<ReleaseCandidate>,
    pub requested: usize,
    pub resolved: usize,
    pub errors: Vec<ProviderFailure>,
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub struct ArtworkCandidate {
    bytes: Vec<u8>,
    role: ArtworkRole,
    source_reference: String,
    provider_release_id: Option<String>,
    exact_release: bool,
    rights: Option<String>,
}

impl ArtworkCandidate {
    pub fn new(
        bytes: Vec<u8>,
        role: ArtworkRole,
        source_reference: impl Into<String>,
        provider_release_id: Option<String>,
        exact_release: bool,
        rights: Option<String>,
    ) -> Result<Self> {
        let source_reference = source_reference.into();
        if source_reference.chars().any(char::is_control) || source_reference.len() > 4096 {
            return Err(crate::Error::Provider(
                "invalid artwork source reference".into(),
            ));
        }
        Ok(Self {
            bytes,
            role,
            source_reference,
            provider_release_id,
            exact_release,
            rights,
        })
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub const fn role(&self) -> &ArtworkRole {
        &self.role
    }

    #[must_use]
    pub fn source_reference(&self) -> &str {
        &self.source_reference
    }

    #[must_use]
    pub fn provider_release_id(&self) -> Option<&str> {
        self.provider_release_id.as_deref()
    }

    #[must_use]
    pub const fn exact_release(&self) -> bool {
        self.exact_release
    }

    #[must_use]
    pub fn rights(&self) -> Option<&str> {
        self.rights.as_deref()
    }
}

impl SearchPage {
    pub(crate) const fn is_complete(&self) -> bool {
        self.complete
            && self.errors.is_empty()
            && self.requested == self.resolved
            && self.resolved == self.candidates.len()
    }

    #[must_use]
    pub const fn complete(candidates: Vec<ReleaseCandidate>) -> Self {
        let resolved = candidates.len();
        Self {
            candidates,
            requested: resolved,
            resolved,
            errors: Vec::new(),
            complete: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackCandidate {
    pub provider: String,
    pub external_id: String,
    pub title: String,
    pub artist: String,
    pub length_ms: Option<u64>,
    pub provider_score: f64,
    pub release_external_id: Option<String>,
}

/// Keep the first result for each identifier, in provider order.
pub(crate) fn bounded_unique<T, K: Eq + std::hash::Hash>(
    items: Vec<T>,
    limit: u32,
    key: impl Fn(&T) -> K,
) -> (Vec<T>, bool) {
    let count = items.len();
    let mut seen = std::collections::HashSet::new();
    let kept: Vec<_> = items
        .into_iter()
        .filter(|item| seen.insert(key(item)))
        .take(limit as usize)
        .collect();
    let incomplete = kept.len() != count;
    (kept, incomplete)
}

pub(crate) async fn bounded_search<T>(
    limit: u32,
    search: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if !(1..=100).contains(&limit) {
        return Err(crate::Error::Config(
            "Search limits must be between 1 and 100.".into(),
        ));
    }
    tokio::time::timeout(std::time::Duration::from_secs(60), search)
        .await
        .map_err(|_error| crate::Error::Provider("The search exceeded 60 seconds.".into()))?
}

pub(crate) fn retry_delay(
    response: &reqwest::Response,
    attempt: u32,
) -> Result<std::time::Duration> {
    let Some(value) = response.headers().get(reqwest::header::RETRY_AFTER) else {
        return Ok(exponential_delay(attempt));
    };
    let invalid = || {
        crate::Error::Provider("The Retry-After header is invalid or exceeds 60 seconds.".into())
    };
    let text = value.to_str().map_err(|_error| invalid())?.trim();
    let seconds = if let Ok(seconds) = text.parse::<u64>() {
        seconds
    } else {
        let date = text.strip_suffix("GMT").ok_or_else(invalid)?;
        let timestamp = jiff::Timestamp::strptime("%a, %d %b %Y %T %z", format!("{date}+0000"))
            .map_err(|_error| invalid())?;
        u64::try_from(
            timestamp
                .as_second()
                .saturating_sub(jiff::Timestamp::now().as_second()),
        )
        .unwrap_or(0)
    };
    if seconds > 60 {
        return Err(invalid());
    }
    Ok(std::time::Duration::from_secs(seconds))
}

pub(crate) fn exponential_delay(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_millis(250 * 2_u64.saturating_pow(attempt.min(5)))
}

#[async_trait]
pub trait MetadataProvider: Send + Sync {
    fn name(&self) -> &'static str;

    async fn search_releases(&self, query: &ReleaseQuery, limit: u32) -> Result<SearchPage>;

    /// Resolve a known provider release ID without fuzzy text search.
    async fn lookup_release(&self, id: &ProviderEntityId) -> Result<ReleaseCandidate> {
        Err(crate::Error::Provider(format!(
            "{} does not support direct {:?} lookup",
            self.name(),
            id.kind()
        )))
    }

    async fn search_tracks(&self, _query: &TrackQuery, _limit: u32) -> Result<Vec<TrackCandidate>> {
        Ok(Vec::new())
    }

    async fn lookup_track(&self, _track_id: &str) -> Result<TrackCandidate> {
        Err(crate::Error::Provider(format!(
            "{} does not support track lookup",
            self.name()
        )))
    }

    async fn fetch_cover_art(&self, release_id: &str) -> Result<Option<Vec<u8>>>;

    async fn fetch_cover_art_for(
        &self,
        provider_name: &str,
        release_id: &str,
    ) -> Result<Option<Vec<u8>>> {
        if provider_name == self.name() {
            self.fetch_cover_art(release_id).await
        } else {
            Ok(None)
        }
    }

    fn take_warnings(&self) -> Vec<String> {
        Vec::new()
    }

    async fn fetch_artwork_for(
        &self,
        provider_name: &str,
        release_id: &str,
    ) -> Result<Vec<ArtworkCandidate>> {
        if provider_name != self.name() {
            return Err(crate::Error::Provider(format!(
                "Unknown artwork provider {provider_name}"
            )));
        }
        self.fetch_artwork(release_id).await
    }

    /// Fetch typed artwork and provenance. Implementations may return several roles.
    async fn fetch_artwork(&self, release_id: &str) -> Result<Vec<ArtworkCandidate>> {
        self.fetch_cover_art(release_id).await?.map_or_else(
            || Ok(Vec::new()),
            |bytes| {
                ArtworkCandidate::new(
                    bytes,
                    ArtworkRole::Front,
                    String::new(),
                    Some(release_id.to_owned()),
                    true,
                    None,
                )
                .map(|artwork| vec![artwork])
            },
        )
    }
}

#[cfg(test)]
pub(crate) async fn check_provider_redirect(client: &reqwest::Client) -> Result<()> {
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::net::TcpListener;

    let source = TcpListener::bind("127.0.0.1:0").await?;
    let destination = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/cover", source.local_addr()?);
    let target = destination.local_addr()?;
    let redirect = async {
        let (mut stream, _) = source.accept().await?;
        let mut lines = BufReader::new(&mut stream).lines();
        while lines
            .next_line()
            .await?
            .is_some_and(|line| !line.is_empty())
        {}
        let response = format!("HTTP/1.1 302 Found\r\nLocation: http://{target}/image\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).await
    };
    let request = async {
        tokio::select! {
            response = client.get(url).send() => response.is_ok_and(|r| r.status().is_redirection()),
            _ = destination.accept() => false,
        }
    };
    let (sent, blocked) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(redirect, request)
    })
    .await
    .map_err(|_error| crate::Error::Provider("local redirect test timed out".into()))?;
    sent?;
    assert!(
        blocked,
        "provider followed a redirect to another untrusted origin"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_id_deserialization_enforces_constructor_limits() -> Result<()> {
        for (provider, value) in [
            (String::new(), "123".into()),
            ("   ".into(), "123".into()),
            ("bad\nprovider".into(), "123".into()),
            ("x".repeat(129), "123".into()),
            ("discogs".into(), String::new()),
            ("discogs".into(), "   ".into()),
            ("discogs".into(), "bad\nid".into()),
            ("discogs".into(), "x".repeat(513)),
        ] {
            assert!(ProviderEntityId::new(&provider, ProviderEntityKind::Release, &value).is_err());
            assert!(
                serde_json::from_value::<ProviderEntityId>(serde_json::json!({
                    "provider": provider,
                    "kind": ProviderEntityKind::Release,
                    "value": value,
                }))
                .is_err(),
                "constructor-invalid provider ID passed JSON validation"
            );
        }
        let valid = ProviderEntityId::new(
            "x".repeat(128),
            ProviderEntityKind::Release,
            "y".repeat(512),
        )?;
        let encoded = serde_json::to_value(&valid)?;
        assert_eq!(serde_json::from_value::<ProviderEntityId>(encoded)?, valid);
        Ok(())
    }
}
