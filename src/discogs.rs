//! Built-in Discogs release and track metadata provider.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use num_traits::ToPrimitive;
use reqwest::{Response, StatusCode};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::config::DiscogsConfig;
use crate::provider::{
    artwork_redirects, trusted_https, MetadataProvider, ProviderEntityId, ProviderEntityKind,
    ProviderTrack, ReleaseCandidate, ReleaseQuery, SearchPage, TrackCandidate, TrackQuery,
};
use crate::{Error, Result};

const API_BASE: &str = "https://api.discogs.com";
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

pub struct DiscogsProvider {
    http: reqwest::Client,
    images: reqwest::Client,
    authorization: reqwest::header::HeaderValue,
    next_request: Mutex<Instant>,
    request_interval: Duration,
    max_retries: u32,
}

fn image_host(host: &str) -> bool {
    matches!(
        host,
        "i.discogs.com" | "img.discogs.com" | "api-img.discogs.com"
    )
}

#[derive(Debug, Deserialize)]
struct SearchResponse {
    pagination: Option<Pagination>,
    results: Vec<SearchResult>,
}

#[derive(Debug, Deserialize)]
struct Pagination {
    items: usize,
}

#[derive(Debug, Deserialize)]
struct SearchResult {
    id: u64,
}

#[derive(Debug, Deserialize)]
struct Release {
    id: u64,
    title: String,
    #[serde(default)]
    artists_sort: String,
    year: Option<i32>,
    #[serde(default)]
    tracklist: Vec<ReleaseTrack>,
    #[serde(default)]
    images: Vec<ReleaseImage>,
}

#[derive(Debug, Deserialize)]
struct ReleaseTrack {
    position: String,
    title: String,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    artists: Vec<ReleaseArtist>,
}

#[derive(Debug, Deserialize)]
struct ReleaseArtist {
    name: String,
}

#[derive(Debug, Deserialize)]
struct ReleaseImage {
    #[serde(rename = "type")]
    image_type: String,
    uri: String,
}

impl DiscogsProvider {
    pub fn new(config: &DiscogsConfig, mut token: String) -> Result<Self> {
        config.validate()?;
        if token.trim().is_empty() {
            return Err(Error::Config("RSBTS_DISCOGS_TOKEN cannot be empty".into()));
        }
        token.insert_str(0, "Discogs token=");
        let mut authorization = reqwest::header::HeaderValue::try_from(token)
            .map_err(|_error| Error::Config("invalid Discogs token".into()))?;
        authorization.set_sensitive(true);
        let client = |redirect| {
            reqwest::Client::builder()
                .user_agent(&config.user_agent)
                .timeout(Duration::from_secs(30))
                .redirect(redirect)
                .build()
                .map_err(|error| Error::Provider(format!("cannot create HTTP client: {error}")))
        };
        Ok(Self {
            http: client(reqwest::redirect::Policy::none())?,
            images: client(artwork_redirects(image_host))?,
            authorization,
            next_request: Mutex::new(Instant::now()),
            request_interval: Duration::try_from_secs_f64(config.rate_limit_seconds)
                .map_err(|error| Error::Config(format!("invalid Discogs rate limit: {error}")))?,
            max_retries: config.max_retries,
        })
    }

    async fn reserve_request_slot(&self) -> Result<()> {
        let scheduled = {
            let mut next = self.next_request.lock().await;
            let now = Instant::now();
            let scheduled = (*next).max(now);
            *next = scheduled
                .checked_add(self.request_interval)
                .ok_or_else(|| {
                    Error::Config("The provider interval exceeds the clock range.".into())
                })?;
            scheduled
        };
        tokio::time::sleep_until(tokio::time::Instant::from_std(scheduled)).await;
        Ok(())
    }

    async fn get_with_retry(&self, url: &str) -> Result<Response> {
        self.send_with_retry(self.api_request(url)?).await
    }

    fn api_request(&self, url: &str) -> Result<reqwest::RequestBuilder> {
        let url = reqwest::Url::parse(url)
            .map_err(|_error| Error::Provider("invalid Discogs API URL".into()))?;
        if !trusted_https(&url, |host| host == "api.discogs.com") {
            return Err(Error::Provider("refusing untrusted Discogs API URL".into()));
        }
        Ok(self
            .http
            .get(url)
            .header(reqwest::header::AUTHORIZATION, self.authorization.clone()))
    }

    fn image_request(&self, url: &str) -> Result<reqwest::RequestBuilder> {
        let url = reqwest::Url::parse(url)
            .map_err(|_error| Error::Provider("invalid Discogs image URL".into()))?;
        if !trusted_https(&url, image_host) {
            return Err(Error::Provider(
                "refusing untrusted Discogs image URL".into(),
            ));
        }
        Ok(self.images.get(url))
    }

    async fn send_with_retry(&self, request: reqwest::RequestBuilder) -> Result<Response> {
        let mut attempt = 0;
        loop {
            self.reserve_request_slot().await?;
            let response = request
                .try_clone()
                .ok_or_else(|| Error::Provider("cannot repeat Discogs request".into()))?
                .send()
                .await;
            match response {
                Ok(value) if !is_transient(value.status()) || attempt >= self.max_retries => {
                    return Ok(value)
                }
                Ok(response) => {
                    tokio::time::sleep(crate::provider::retry_delay(&response, attempt)?).await;
                }
                Err(_) if attempt < self.max_retries => {
                    tokio::time::sleep(crate::provider::exponential_delay(attempt)).await;
                }
                Err(error) => return Err(Error::Provider(error.to_string())),
            }
            attempt += 1;
        }
    }

    async fn search_ids(
        &self,
        artist: &str,
        field: &str,
        value: &str,
        limit: u32,
    ) -> Result<(Vec<u64>, bool)> {
        let url = format!(
            "{API_BASE}/database/search?type=release&artist={}&{field}={}&per_page={limit}",
            urlencoding::encode(artist),
            urlencoding::encode(value),
        );
        let response = self.get_with_retry(&url).await?;
        ensure_success(&response, "Discogs search")?;
        let response: SearchResponse = decode_json_limited(response, "Discogs search").await?;
        let (results, truncated) =
            crate::provider::bounded_unique(response.results, limit, |r| r.id);
        let incomplete = truncated
            || response
                .pagination
                .is_some_and(|page| page.items > results.len());
        Ok((
            results.into_iter().map(|result| result.id).collect(),
            incomplete,
        ))
    }

    async fn get_release(&self, id: &str) -> Result<Release> {
        let parsed = id
            .parse::<u64>()
            .map_err(|_error| Error::Provider(format!("invalid Discogs release ID: {id}")))?;
        let response = self
            .get_with_retry(&format!("{API_BASE}/releases/{parsed}"))
            .await?;
        ensure_success(&response, "Discogs release lookup")?;
        let release: Release = decode_json_limited(response, "Discogs release lookup").await?;
        if release.id != parsed {
            return Err(Error::Provider(
                "Discogs returned a different release.".into(),
            ));
        }
        Ok(release)
    }
}

#[async_trait]
impl MetadataProvider for DiscogsProvider {
    fn name(&self) -> &'static str {
        "discogs"
    }

    async fn search_releases(&self, query: &ReleaseQuery, limit: u32) -> Result<SearchPage> {
        crate::provider::bounded_search(limit, async {
            let (ids, incomplete) = self
                .search_ids(&query.artist, "release_title", &query.album, limit)
                .await?;
            let requested = ids.len();
            let mut candidates = Vec::new();
            let mut errors = Vec::new();
            let count = requested.max(1);
            for (index, id) in ids.into_iter().enumerate() {
                match self.get_release(&id.to_string()).await {
                    Ok(release) => {
                        let index = index.to_f64().unwrap_or(f64::MAX);
                        let count = count.to_f64().unwrap_or(f64::MAX);
                        candidates.push(release_candidate(release, 1.0 - index / count, false));
                    }
                    Err(error) => errors.push(crate::provider::ProviderFailure {
                        external_id: Some(id.to_string()),
                        detail: error.to_string(),
                        retriable: true,
                    }),
                }
            }
            let resolved = candidates.len();
            Ok(SearchPage {
                candidates,
                requested,
                resolved,
                complete: !incomplete && errors.is_empty(),
                errors,
            })
        })
        .await
    }

    async fn search_tracks(&self, query: &TrackQuery, limit: u32) -> Result<Vec<TrackCandidate>> {
        crate::provider::bounded_search(limit, async {
            let (ids, _) = self
                .search_ids(&query.artist, "track", &query.title, limit)
                .await?;
            let mut candidates = Vec::new();
            for id in ids {
                let release = self.get_release(&id.to_string()).await?;
                let release_id = release.id.to_string();
                let release_artist = release.artists_sort.clone();
                for track in release.tracklist {
                    if track.title.eq_ignore_ascii_case(&query.title) {
                        candidates.push(track_candidate(&track, &release_artist, &release_id));
                        if candidates.len() == limit as usize {
                            return Ok(candidates);
                        }
                    }
                }
            }
            Ok(candidates)
        })
        .await
    }

    async fn lookup_release(&self, id: &ProviderEntityId) -> Result<ReleaseCandidate> {
        if id.provider() != self.name() || id.kind() != ProviderEntityKind::Release {
            return Err(Error::Provider(
                "Discogs direct release lookup requires a Discogs release ID".into(),
            ));
        }
        Ok(release_candidate(
            self.get_release(id.value()).await?,
            1.0,
            true,
        ))
    }

    async fn lookup_track(&self, track_id: &str) -> Result<TrackCandidate> {
        let (release_id, position) = track_id.split_once(':').ok_or_else(|| {
            Error::Provider("Discogs track IDs use release:position syntax".into())
        })?;
        let release = self.get_release(release_id).await?;
        let track = release
            .tracklist
            .iter()
            .find(|track| track.position == position)
            .ok_or_else(|| Error::Provider(format!("Discogs track does not exist: {track_id}")))?;
        Ok(track_candidate(track, &release.artists_sort, release_id))
    }

    async fn fetch_cover_art(&self, release_id: &str) -> Result<Option<Vec<u8>>> {
        Ok(self
            .fetch_artwork(release_id)
            .await?
            .into_iter()
            .next()
            .map(|candidate| candidate.bytes().to_vec()))
    }

    async fn fetch_artwork(
        &self,
        release_id: &str,
    ) -> Result<Vec<crate::provider::ArtworkCandidate>> {
        let release = self.get_release(release_id).await?;
        let Some(image) = release
            .images
            .iter()
            .find(|image| image.image_type == "primary")
        else {
            return Ok(Vec::new());
        };
        let mut response = self
            .send_with_retry(self.image_request(&image.uri)?)
            .await?;
        ensure_success(&response, "Discogs cover-art lookup")?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| Error::Provider(error.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
                return Err(Error::Provider("Discogs cover art is too large".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(vec![crate::provider::ArtworkCandidate::new(
            bytes,
            crate::artwork::ArtworkRole::Front,
            image.uri.clone(),
            Some(release_id.to_owned()),
            true,
            Some("Discogs artwork. Rights remain with the rights holder.".into()),
        )?])
    }
}

fn release_candidate(release: Release, provider_score: f64, explicit_id: bool) -> ReleaseCandidate {
    let artist = release.artists_sort.clone();
    let release_id = release.id.to_string();
    let tracks = release
        .tracklist
        .iter()
        .map(|track| {
            let (disc, number) = parse_position(&track.position);
            ProviderTrack {
                external_id: String::new(),
                release_track_external_id: Some(format!("{}:{}", release.id, track.position)),
                title: track.title.clone(),
                artist: track_artist(track, &artist),
                number,
                printed_position: Some(track.position.clone()),
                disc,
                length_ms: parse_duration(&track.duration),
                is_hidden: false,
                is_data_track: false,
                pregap_ms: None,
            }
        })
        .collect();
    ReleaseCandidate {
        provider: "discogs".into(),
        external_id: release_id,
        title: release.title,
        artist,
        year: release.year,
        provider_score,
        tracks,
        edition: crate::provider::EditionEvidence {
            explicit_id,
            ..crate::provider::EditionEvidence::default()
        },
    }
}

fn track_candidate(track: &ReleaseTrack, release_artist: &str, release_id: &str) -> TrackCandidate {
    TrackCandidate {
        provider: "discogs".into(),
        external_id: format!("{release_id}:{}", track.position),
        title: track.title.clone(),
        artist: track_artist(track, release_artist),
        length_ms: parse_duration(&track.duration),
        provider_score: 1.0,
        release_external_id: Some(release_id.into()),
    }
}

fn track_artist(track: &ReleaseTrack, fallback: &str) -> String {
    if track.artists.is_empty() {
        fallback.to_string()
    } else {
        track
            .artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn parse_position(value: &str) -> (Option<u32>, Option<u32>) {
    for separator in ['-', '.'] {
        if let Some((disc, track)) = value.split_once(separator) {
            let disc = disc.trim().parse().ok();
            let track = track.trim().parse().ok();
            if disc.is_some() && track.is_some() {
                return (disc, track);
            }
        }
    }
    let digits = value
        .chars()
        .skip_while(|character| !character.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    (None, digits.parse().ok())
}

fn parse_duration(value: &str) -> Option<u64> {
    let (minutes, seconds) = value.split_once(':')?;
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.parse::<u64>().ok()?;
    Some(minutes.saturating_mul(60_000) + seconds.saturating_mul(1_000))
}

fn is_transient(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

fn ensure_success(response: &Response, operation: &str) -> Result<()> {
    if response.status().is_success() {
        Ok(())
    } else {
        Err(Error::Provider(format!(
            "{operation} returned HTTP {}",
            response.status()
        )))
    }
}

async fn decode_json_limited<T: DeserializeOwned>(
    mut response: Response,
    operation: &str,
) -> Result<T> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::Provider(error.to_string()))?
    {
        if bytes.len().saturating_add(chunk.len()) > MAX_METADATA_BYTES {
            return Err(Error::Provider(format!(
                "{operation} response is too large"
            )));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| Error::Provider(format!("invalid {operation} response: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn local_response(payload: &[u8]) -> Result<Response> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let provider = DiscogsProvider::new(&DiscogsConfig::default(), "dummy".into())?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/fixture", listener.local_addr()?);
        let serve = async {
            let (mut socket, _) = listener.accept().await?;
            let mut bytes = [0; 1024];
            assert!(socket.read(&mut bytes).await? > 0);
            socket.write_all(payload).await?;
            socket.shutdown().await
        };
        let request = provider.send_with_retry(provider.images.get(url));
        let (result, sent) =
            tokio::join!(tokio::time::timeout(Duration::from_secs(2), request), serve);
        sent?;
        result.map_err(|_error| Error::Provider("retried too early".into()))?
    }

    #[tokio::test]
    async fn audit_provider_long_retry_does_not_repeat() {
        let response = local_response(
            b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        assert!(matches!(response,Err(Error::Provider(detail)) if detail.contains("Retry-After")));
    }

    #[tokio::test]
    async fn audit_provider_incomplete_body_is_an_error() -> Result<()> {
        let response = local_response(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{}").await?;
        assert!(decode_json_limited::<serde_json::Value>(response, "search")
            .await
            .is_err());
        Ok(())
    }

    #[tokio::test]
    async fn provider_origin_blocks_credentials_before_the_first_request() -> Result<()> {
        use tokio::io::{AsyncBufReadExt as _, BufReader};
        let provider = DiscogsProvider::new(&DiscogsConfig::default(), "dummy-secret".into())?;
        let untrusted = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/image", untrusted.local_addr()?);
        let capture = async {
            let (stream, _) = untrusted.accept().await?;
            let mut lines = BufReader::new(stream).lines();
            while let Some(line) = lines.next_line().await? {
                assert!(
                    !line.contains("dummy-secret"),
                    "sent Discogs credentials to an untrusted image server"
                );
                if line.is_empty() {
                    break;
                }
            }
            Err(Error::Provider("connected to an untrusted origin".into()))
        };
        tokio::select! {
            result = provider.get_with_retry(&url) => assert!(result.is_err()),
            result = capture => return result,
        }
        Ok(())
    }

    #[tokio::test]
    async fn provider_origin_blocks_discogs_redirects() -> Result<()> {
        let provider = DiscogsProvider::new(&DiscogsConfig::default(), "dummy-secret".into())?;
        crate::provider::check_provider_redirect(&provider.http).await?;
        crate::provider::check_provider_redirect(&provider.images).await
    }

    #[test]
    fn provider_origin_keeps_authorization_off_image_requests(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        use reqwest::header::AUTHORIZATION;

        let provider = DiscogsProvider::new(&DiscogsConfig::default(), "dummy-secret".into())?;
        let api = provider
            .api_request("https://api.discogs.com/releases/1")?
            .build()?;
        assert_eq!(api.headers()[AUTHORIZATION], "Discogs token=dummy-secret");
        assert!(api.headers()[AUTHORIZATION].is_sensitive());
        let image = provider
            .image_request("https://i.discogs.com/cover.jpg")?
            .build()?;
        assert!(
            !image.headers().contains_key(AUTHORIZATION),
            "image request carries credentials"
        );
        for url in [
            "https://api.discogs.com.example.org/",
            "https://i.discogs.com.example.org/",
            "https://user:pass@i.discogs.com/",
            "https://api.discogs.com:444/",
            "https://i.discogs.com:444/",
            "http://api.discogs.com/",
            "http://i.discogs.com/",
        ] {
            assert!(provider.api_request(url).is_err(), "{url}");
            assert!(provider.image_request(url).is_err(), "{url}");
        }
        Ok(())
    }

    #[test]
    fn parses_discogs_positions_and_durations() {
        assert_eq!(parse_position("A2"), (None, Some(2)));
        assert_eq!(parse_position("2-03"), (Some(2), Some(3)));
        assert_eq!(parse_duration("3:45"), Some(225_000));
        assert_eq!(parse_duration(""), None);
    }
}
