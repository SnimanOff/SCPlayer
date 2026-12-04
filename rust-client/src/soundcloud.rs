mod models;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail, ensure};
use regex::bytes::Regex;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue, RETRY_AFTER};
use reqwest::{Response, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::{Mutex, OnceCell};
use url::Url;

pub use models::{Mix, Page, Playlist, Selection, Track, User};
use models::{MixShelf, PlaylistContents, TrackItem};

const API: &str = "https://api-v2.soundcloud.com/";
const HOME: &str = "https://soundcloud.com/";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36";
const PAGE_SIZE: &str = "30";
const API_LIMIT: usize = 8 * 1024 * 1024;
const HTML_LIMIT: usize = 2 * 1024 * 1024;
const ARTWORK_LIMIT: usize = 4 * 1024 * 1024;

static HYDRATION_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#""hydratable"\s*:\s*"apiClient"\s*,\s*"data"\s*:\s*\{\s*"id"\s*:\s*"([A-Za-z0-9]{32})""#,
    )
    .expect("valid SoundCloud hydration pattern")
});
static ASSET_SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<script\b[^>]*\bsrc\s*=\s*["'](https://a-v2\.sndcdn\.com/assets/[A-Za-z0-9._-]+\.js)["']"#)
        .expect("valid SoundCloud script pattern")
});
static SCRIPT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bclient_id\s*[=:]\s*["']([A-Za-z0-9]{32})["']"#)
        .expect("valid SoundCloud client ID pattern")
});

#[derive(Clone)]
pub struct Client {
    shared: Arc<Transport>,
    account: Option<Arc<Account>>,
}

struct Transport {
    http: OnceCell<reqwest::Client>,
    api: Url,
    home: Url,
    cache: PathBuf,
    id: Mutex<Option<Arc<str>>>,
}

struct Account {
    authorization: HeaderValue,
    profile: OnceCell<User>,
    expired: AtomicBool,
}

#[derive(Debug)]
pub struct AccountExpired;

impl fmt::Display for AccountExpired {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Сессия SoundCloud истекла. Подключите аккаунт снова.")
    }
}

impl std::error::Error for AccountExpired {}

impl Client {
    pub fn new(cache_dir: PathBuf, token: Option<String>) -> Result<Self> {
        let cache = cache_dir.join("client_id");
        let id = std::fs::read_to_string(&cache)
            .ok()
            .filter(|value| valid_client_id(value.trim()))
            .map(|value| Arc::from(value.trim()));
        let client = Self {
            shared: Arc::new(Transport {
                http: OnceCell::new(),
                api: Url::parse(API).expect("valid SoundCloud API URL"),
                home: Url::parse(HOME).expect("valid SoundCloud website URL"),
                cache,
                id: Mutex::new(id),
            }),
            account: None,
        };
        client.with_token(token)
    }

    pub fn with_token(&self, token: Option<String>) -> Result<Self> {
        let account = if let Some(token) = token {
            let token = token.trim();
            ensure!(
                (16..=256).contains(&token.len())
                    && token
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
                "Некорректный токен веб-сессии SoundCloud"
            );
            let mut authorization = HeaderValue::from_str(&format!("OAuth {token}"))
                .map_err(|_| anyhow!("Некорректный токен веб-сессии SoundCloud"))?;
            authorization.set_sensitive(true);
            Some(Arc::new(Account {
                authorization,
                profile: OnceCell::new(),
                expired: AtomicBool::new(false),
            }))
        } else {
            None
        };
        Ok(Self {
            shared: self.shared.clone(),
            account,
        })
    }

    pub async fn search(&self, query: &str, next: Option<&str>) -> Result<Page<Track>> {
        let endpoint = match next {
            Some(next) => self.endpoint(next)?,
            None => {
                let mut url = self.paged(&["search", "tracks"]);
                url.query_pairs_mut().append_pair("q", query.trim());
                url
            }
        };
        let mut page: Page<Track> = self.get(endpoint, false).await?;
        page.collection.retain(valid_track);
        Ok(page)
    }

    pub async fn related(&self, key: &str, next: Option<&str>) -> Result<Page<Track>> {
        let endpoint = match next {
            Some(next) => self.endpoint(next)?,
            None => self.paged(&["tracks", key, "related"]),
        };
        let mut page: Page<Track> = self.get(endpoint, false).await?;
        page.collection.retain(valid_track);
        Ok(page)
    }

    pub async fn me(&self) -> Result<User> {
        let account = self.require_account()?;
        let user = account
            .profile
            .get_or_try_init(|| async {
                let user: User = self.get(self.path(&["me"]), true).await?;
                ensure!(!user.key().is_empty(), "SoundCloud не вернул профиль");
                Ok::<User, anyhow::Error>(user)
            })
            .await?;
        Ok(user.clone())
    }

    pub async fn playlists(&self, next: Option<&str>) -> Result<Page<Playlist>> {
        let endpoint = match next {
            Some(next) => self.endpoint(next)?,
            None => self.paged(&["users", &self.me().await?.key(), "playlists_without_albums"]),
        };
        let mut page: Page<Playlist> = self.get(endpoint, true).await?;
        page.collection
            .retain(|playlist| !playlist.key().is_empty());
        Ok(page)
    }

    pub async fn playlist_tracks(&self, key: &str) -> Result<Vec<Track>> {
        let mut endpoint = self.path(&["playlists", key]);
        endpoint
            .query_pairs_mut()
            .append_pair("representation", "full");
        let playlist: PlaylistContents = self.get(endpoint, false).await?;
        self.fill(playlist.tracks).await
    }

    pub async fn likes(&self, next: Option<&str>) -> Result<Page<Track>> {
        let endpoint = match next {
            Some(next) => self.endpoint(next)?,
            None => self.paged(&["users", &self.me().await?.key(), "track_likes"]),
        };
        let page: Page<TrackItem> = self.get(endpoint, true).await?;
        Ok(Page {
            collection: page
                .collection
                .into_iter()
                .filter_map(|item| item.track.filter(valid_track))
                .collect(),
            next_href: page.next_href,
        })
    }

    pub async fn feed(&self, next: Option<&str>) -> Result<Page<Track>> {
        let endpoint = match next {
            Some(next) => self.endpoint(next)?,
            None => self.paged(&["stream"]),
        };
        let page: Page<TrackItem> = self.get(endpoint, true).await?;
        let mut seen = HashSet::with_capacity(page.collection.len());
        Ok(Page {
            collection: page
                .collection
                .into_iter()
                .filter(|item| {
                    item.kind
                        .as_deref()
                        .is_some_and(|kind| kind.starts_with("track"))
                })
                .filter_map(|item| item.track.filter(valid_track))
                .filter(|track| seen.insert(track.resource_id()))
                .collect(),
            next_href: page.next_href,
        })
    }

    pub async fn mixes(&self) -> Result<Vec<Selection>> {
        let mut endpoint = self.path(&["mixed-selections"]);
        endpoint.query_pairs_mut().append_pair("limit", "20");
        let page: Page<MixShelf> = self.get(endpoint, false).await?;
        Ok(page
            .collection
            .into_iter()
            .map(|item| Selection {
                title: item.title,
                mixes: item
                    .items
                    .collection
                    .into_iter()
                    .filter_map(|mix| mix.into_mix())
                    .collect(),
            })
            .filter(|shelf| !shelf.mixes.is_empty())
            .collect())
    }

    pub async fn mix_tracks(&self, mix: &Mix) -> Result<Vec<Track>> {
        if !mix.tracks.is_empty() {
            return self.fill(mix.tracks.clone()).await;
        }
        if mix.key.starts_with("soundcloud:system-playlists:") {
            let playlist: PlaylistContents = self
                .get(self.path(&["system-playlists", &mix.key]), false)
                .await?;
            return self.fill(playlist.tracks).await;
        }
        self.playlist_tracks(&mix.key).await
    }

    pub async fn stream(&self, track: &Track) -> Result<String> {
        let key = track.key();
        ensure!(!key.is_empty(), "У трека нет идентификатора SoundCloud");
        ensure!(!track.is_blocked(), "Трек недоступен вне SoundCloud");
        let details;
        let track = if track.media.transcodings.is_empty() || track.track_authorization.is_empty() {
            details = self
                .get::<Track>(self.path(&["tracks", &key]), false)
                .await?;
            &details
        } else {
            track
        };
        ensure!(!track.is_blocked(), "Трек недоступен вне SoundCloud");
        let mut candidates: Vec<_> = track
            .media
            .transcodings
            .iter()
            .filter_map(|item| item.rank(track.is_preview()).map(|rank| (rank, item)))
            .collect();
        candidates.sort_by_key(|(rank, _)| *rank);
        let mut error = anyhow!("SoundCloud не предоставил аудиопоток для этого трека");
        for (_, candidate) in candidates {
            let mut endpoint = match self.endpoint(&candidate.url) {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    error = err;
                    continue;
                }
            };
            replace_query(
                &mut endpoint,
                "track_authorization",
                &track.track_authorization,
            );
            #[derive(Deserialize)]
            struct Stream {
                url: String,
            }
            match self.get::<Stream>(endpoint, false).await {
                Ok(stream) => match media_url(&stream.url) {
                    Ok(url) => return Ok(url.into()),
                    Err(err) => error = err,
                },
                Err(err) => error = err,
            }
        }
        Err(error)
    }

    pub async fn artwork(&self, url: &str) -> Result<Vec<u8>> {
        let mut url = media_url(url)?;
        if let Some(path) = url.path().strip_suffix("-large.jpg") {
            url.set_path(&format!("{path}-t200x200.jpg"));
        }
        self.shared.fetch(url, ARTWORK_LIMIT).await
    }

    async fn fill(&self, tracks: Vec<Track>) -> Result<Vec<Track>> {
        let mut seen = HashSet::new();
        let missing: Vec<u64> = tracks
            .iter()
            .filter(|track| track.title.is_empty())
            .filter_map(Track::resource_id)
            .filter(|id| seen.insert(*id))
            .collect();
        if missing.is_empty() {
            return Ok(tracks.into_iter().filter(valid_track).collect());
        }
        let mut loaded = HashMap::with_capacity(missing.len());
        for track in &tracks {
            if !track.title.is_empty()
                && let Some(id) = track.resource_id()
                && seen.remove(&id)
            {
                loaded.insert(id, track.clone());
            }
        }
        let pending: Vec<_> = missing.into_iter().filter(|id| seen.contains(id)).collect();
        for batch in pending.chunks(50) {
            let mut endpoint = self.path(&["tracks"]);
            let ids = batch
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(",");
            endpoint.query_pairs_mut().append_pair("ids", &ids);
            let page: Page<Track> = self.get(endpoint, false).await?;
            loaded.extend(
                page.collection
                    .into_iter()
                    .filter(|track| !track.title.is_empty())
                    .filter_map(|track| Some((track.resource_id()?, track))),
            );
        }
        Ok(tracks
            .into_iter()
            .filter_map(|track| {
                if track.title.is_empty() {
                    loaded.get(&track.resource_id()?).cloned()
                } else {
                    valid_track(&track).then_some(track)
                }
            })
            .collect())
    }

    fn path(&self, segments: &[&str]) -> Url {
        let mut url = self.shared.api.clone();
        url.path_segments_mut()
            .expect("API URL accepts path segments")
            .pop_if_empty()
            .extend(segments.iter().copied());
        url
    }

    fn paged(&self, segments: &[&str]) -> Url {
        let mut url = self.path(segments);
        url.query_pairs_mut()
            .extend_pairs([("limit", PAGE_SIZE), ("linked_partitioning", "1")]);
        url
    }

    fn endpoint(&self, value: &str) -> Result<Url> {
        let url = self
            .shared
            .api
            .join(value)
            .map_err(|_| anyhow!("SoundCloud вернул некорректную ссылку"))?;
        ensure!(
            url.origin() == self.shared.api.origin() && !has_credentials(&url),
            "SoundCloud вернул ссылку вне API"
        );
        Ok(url)
    }

    fn require_account(&self) -> Result<&Account> {
        match self.account.as_deref() {
            Some(account) if !account.expired.load(Ordering::Acquire) => Ok(account),
            Some(_) => Err(AccountExpired.into()),
            None => bail!("Подключите аккаунт SoundCloud"),
        }
    }

    async fn get<T: DeserializeOwned>(&self, mut endpoint: Url, private: bool) -> Result<T> {
        if private {
            self.require_account()?;
        }
        let mut refreshed = false;
        let mut backoff = 0;
        loop {
            let id = self.shared.client_id().await?;
            replace_query(&mut endpoint, "client_id", &id);
            let account = if private {
                Some(self.require_account()?)
            } else {
                self.account
                    .as_deref()
                    .filter(|account| !account.expired.load(Ordering::Acquire))
            };
            let mut req = self
                .shared
                .http()
                .await?
                .get(endpoint.clone())
                .header(ACCEPT, "application/json");
            if let Some(account) = account {
                req = req.header(AUTHORIZATION, account.authorization.clone());
            }
            let response = req
                .send()
                .await
                .map_err(|_| anyhow!("Нет соединения с SoundCloud"))?;
            let status = response.status();
            if status.is_success() {
                let data = limited(response, API_LIMIT).await?;
                return serde_json::from_slice(&data)
                    .map_err(|_| anyhow!("Некорректный ответ SoundCloud"));
            }
            if status == StatusCode::UNAUTHORIZED {
                if !refreshed {
                    self.shared.invalidate(&id).await;
                    refreshed = true;
                    continue;
                }
                if let Some(account) = account {
                    account.expired.store(true, Ordering::Release);
                    if private {
                        return Err(AccountExpired.into());
                    }
                    continue;
                }
            }
            if status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
                let wait = response
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(1 << backoff);
                if backoff < 2 && wait <= 5 {
                    backoff += 1;
                    drop(response);
                    tokio::time::sleep(Duration::from_secs(wait)).await;
                    continue;
                }
            }
            return Err(status_error(status));
        }
    }
}

impl Transport {
    async fn http(&self) -> Result<&reqwest::Client> {
        self.http
            .get_or_try_init(|| async {
                reqwest::Client::builder()
                    .user_agent(USER_AGENT)
                    .connect_timeout(Duration::from_secs(5))
                    .timeout(Duration::from_secs(15))
                    .pool_idle_timeout(Duration::from_secs(30))
                    .pool_max_idle_per_host(2)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|_| anyhow!("Не удалось запустить HTTP-клиент SoundCloud"))
            })
            .await
    }

    async fn client_id(&self) -> Result<Arc<str>> {
        let mut cached = self.id.lock().await;
        if let Some(id) = cached.as_ref() {
            return Ok(id.clone());
        }
        let id: Arc<str> = tokio::time::timeout(Duration::from_secs(20), self.discover())
            .await
            .map_err(|_| anyhow!("SoundCloud не ответил вовремя"))??
            .into();
        if let Some(dir) = self.cache.parent()
            && tokio::fs::create_dir_all(dir).await.is_ok()
        {
            let _ = tokio::fs::write(&self.cache, id.as_bytes()).await;
        }
        *cached = Some(id.clone());
        Ok(id)
    }

    async fn invalidate(&self, rejected: &Arc<str>) {
        let mut cached = self.id.lock().await;
        if cached.as_ref().is_some_and(|id| Arc::ptr_eq(id, rejected)) {
            *cached = None;
            let _ = tokio::fs::remove_file(&self.cache).await;
        }
    }

    async fn discover(&self) -> Result<String> {
        let html = self.fetch(self.home.clone(), HTML_LIMIT).await?;
        if let Some(id) = extract_id(&HYDRATION_ID, &html) {
            return Ok(id);
        }
        let scripts: Vec<_> = ASSET_SCRIPT
            .captures_iter(&html)
            .map(|capture| capture.extract::<1>().1[0])
            .collect();
        for script in scripts.into_iter().rev().take(8) {
            let Ok(script) = std::str::from_utf8(script) else {
                continue;
            };
            let Ok(url) = media_url(script) else { continue };
            if let Ok(body) = self.fetch(url, API_LIMIT).await
                && let Some(id) = extract_id(&SCRIPT_ID, &body)
            {
                return Ok(id);
            }
        }
        bail!("SoundCloud не опубликовал идентификатор веб-плеера")
    }

    async fn fetch(&self, url: Url, limit: usize) -> Result<Vec<u8>> {
        let response = self
            .http()
            .await?
            .get(url)
            .send()
            .await
            .map_err(|_| anyhow!("Нет соединения с SoundCloud"))?;
        if !response.status().is_success() {
            return Err(status_error(response.status()));
        }
        limited(response, limit).await
    }
}

fn valid_track(track: &Track) -> bool {
    !track.title.is_empty() && track.resource_id().is_some()
}

fn valid_client_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn extract_id(pattern: &Regex, content: &[u8]) -> Option<String> {
    let (_, [id]) = pattern.captures(content)?.extract();
    std::str::from_utf8(id).ok().map(str::to_owned)
}

fn media_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| anyhow!("Некорректный адрес ресурса SoundCloud"))?;
    ensure!(
        url.scheme() == "https"
            && url.port().is_none()
            && !has_credentials(&url)
            && url.host_str().is_some_and(|host| {
                host.ends_with(".sndcdn.com") || host == "playback.media-streaming.soundcloud.cloud"
            }),
        "SoundCloud вернул ссылку вне своего CDN"
    );
    Ok(url)
}

fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

fn replace_query(url: &mut Url, name: &str, value: &str) {
    let query: Vec<_> = url
        .query_pairs()
        .filter(|(key, _)| key != name)
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    url.query_pairs_mut()
        .clear()
        .extend_pairs(query)
        .append_pair(name, value);
}

async fn limited(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    let expected = response.content_length().unwrap_or(0);
    ensure!(expected <= limit as u64, "Ответ SoundCloud слишком большой");
    let mut body = Vec::with_capacity(expected as usize);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow!("Не удалось прочитать ответ SoundCloud"))?
    {
        ensure!(
            chunk.len() <= limit - body.len(),
            "Ответ SoundCloud слишком большой"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn status_error(status: StatusCode) -> anyhow::Error {
    match status {
        StatusCode::UNAUTHORIZED => anyhow!("SoundCloud отклонил запрос"),
        StatusCode::FORBIDDEN | StatusCode::NOT_ACCEPTABLE => {
            anyhow!("SoundCloud ограничил доступ")
        }
        StatusCode::NOT_FOUND => anyhow!("SoundCloud не нашёл запрошенный ресурс"),
        StatusCode::TOO_MANY_REQUESTS => {
            anyhow!("Лимит запросов SoundCloud. Повторите попытку позже.")
        }
        _ => anyhow!("Ошибка SoundCloud (HTTP {})", status.as_u16()),
    }
}
