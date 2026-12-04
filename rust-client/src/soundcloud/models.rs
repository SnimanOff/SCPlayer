use std::fmt;
use std::marker::PhantomData;

use serde::de::{MapAccess, SeqAccess, Visitor, value};
use serde::{Deserialize, Deserializer};

fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct User {
    pub(super) id: u64,
    pub(super) urn: String,
    #[serde(deserialize_with = "null_default")]
    pub username: String,
    #[serde(deserialize_with = "null_default")]
    permalink: String,
    #[serde(deserialize_with = "null_default")]
    avatar_url: String,
}

impl User {
    pub(super) fn key(&self) -> String {
        resource_key(self.id, &self.urn, "users")
    }

    pub fn display_name(&self) -> &str {
        nonempty(&self.username, &self.permalink)
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Track {
    pub(super) id: u64,
    #[serde(deserialize_with = "null_default")]
    urn: String,
    #[serde(deserialize_with = "null_default")]
    pub title: String,
    #[serde(deserialize_with = "null_default")]
    pub user: User,
    #[serde(deserialize_with = "null_default")]
    pub artwork_url: String,
    #[serde(deserialize_with = "null_default")]
    pub permalink_url: String,
    #[serde(deserialize_with = "null_default")]
    pub duration: u64,
    #[serde(deserialize_with = "null_default")]
    policy: String,
    #[serde(deserialize_with = "null_default")]
    access: String,
    #[serde(deserialize_with = "null_default")]
    pub(super) track_authorization: String,
    #[serde(deserialize_with = "null_default")]
    pub(super) media: Media,
    #[serde(deserialize_with = "null_default")]
    publisher_metadata: Publisher,
}

impl Track {
    pub fn key(&self) -> String {
        resource_key(self.id, &self.urn, "tracks")
    }

    pub(super) fn resource_id(&self) -> Option<u64> {
        resource_id(self.id, &self.urn, "tracks")
    }

    pub fn creator(&self) -> &str {
        nonempty(&self.publisher_metadata.artist, self.user.display_name())
    }

    pub fn cover_url(&self) -> &str {
        nonempty(&self.artwork_url, &self.user.avatar_url)
    }

    pub fn is_blocked(&self) -> bool {
        self.policy == "BLOCK" || self.access == "blocked"
    }

    pub fn is_preview(&self) -> bool {
        self.policy == "SNIP" || self.access == "preview"
    }
}

#[derive(Clone, Default, Deserialize)]
struct Publisher {
    #[serde(default, deserialize_with = "null_default")]
    artist: String,
}

#[derive(Clone, Default, Deserialize)]
pub(super) struct Media {
    #[serde(default, deserialize_with = "null_default")]
    pub transcodings: Vec<Transcoding>,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub(super) struct Transcoding {
    pub url: String,
    preset: String,
    snipped: bool,
    #[serde(deserialize_with = "null_default")]
    format: Format,
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
struct Format {
    protocol: String,
}

impl Transcoding {
    pub fn rank(&self, preview_track: bool) -> Option<(bool, u8)> {
        if self.url.is_empty() || (preview_track && !self.snipped) {
            return None;
        }
        let protocol_rank = match self.format.protocol.as_str() {
            "hls" if self.preset.starts_with("aac") => 0,
            "progressive" => 1,
            "hls" if !self.preset.starts_with("abr") => 2,
            "hls" => 3,
            _ => return None,
        };
        Some((self.snipped, protocol_rank))
    }
}

#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Playlist {
    id: u64,
    #[serde(deserialize_with = "null_default")]
    urn: String,
    #[serde(deserialize_with = "null_default")]
    pub title: String,
    pub track_count: usize,
}

#[derive(Deserialize)]
pub(super) struct PlaylistContents {
    #[serde(default, deserialize_with = "null_default")]
    pub tracks: Vec<Track>,
}

impl Playlist {
    pub fn key(&self) -> String {
        resource_key(self.id, &self.urn, "playlists")
    }
}

pub struct Page<T> {
    pub collection: Vec<T>,
    pub next_href: Option<String>,
}

impl<T> Default for Page<T> {
    fn default() -> Self {
        Self {
            collection: Vec::new(),
            next_href: None,
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Page<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Paginated<T> {
            collection: Vec<T>,
            next_href: Option<String>,
        }

        struct PageVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for PageVisitor<T> {
            type Value = Page<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a SoundCloud collection or a JSON array")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let page = Paginated::deserialize(value::MapAccessDeserializer::new(map))?;
                Ok(Page {
                    collection: page.collection,
                    next_href: page.next_href.filter(|next| !next.is_empty()),
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, sequence: A) -> Result<Self::Value, A::Error> {
                Ok(Page {
                    collection: Vec::deserialize(value::SeqAccessDeserializer::new(sequence))?,
                    next_href: None,
                })
            }
        }

        deserializer.deserialize_any(PageVisitor(PhantomData))
    }
}

#[derive(Deserialize)]
pub(super) struct TrackItem {
    pub track: Option<Track>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct MixShelf {
    #[serde(default, deserialize_with = "null_default")]
    pub title: String,
    #[serde(default, deserialize_with = "null_default")]
    pub items: Page<MixItem>,
}

#[derive(Clone)]
pub struct Selection {
    pub title: String,
    pub mixes: Vec<Mix>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum MixId {
    Number(u64),
    Urn(String),
}

#[derive(Deserialize)]
pub(super) struct MixItem {
    id: Option<MixId>,
    kind: Option<String>,
    title: Option<String>,
    short_title: Option<String>,
    tracks: Option<Vec<Track>>,
}

#[derive(Clone)]
pub struct Mix {
    pub key: String,
    pub title: String,
    pub(super) tracks: Vec<Track>,
}

impl MixItem {
    pub fn into_mix(self) -> Option<Mix> {
        let key = match self.id? {
            MixId::Urn(urn) if urn.starts_with("soundcloud:system-playlists:") => urn,
            MixId::Number(id) if id != 0 && self.kind.as_deref() == Some("playlist") => {
                id.to_string()
            }
            _ => return None,
        };
        Some(Mix {
            key,
            title: self
                .short_title
                .filter(|value| !value.trim().is_empty())
                .or(self.title)
                .unwrap_or_default(),
            tracks: self.tracks.unwrap_or_default(),
        })
    }
}

fn resource_key(id: u64, urn: &str, kind: &str) -> String {
    resource_id(id, urn, kind)
        .map(|id| id.to_string())
        .unwrap_or_default()
}

fn resource_id(id: u64, urn: &str, kind: &str) -> Option<u64> {
    if id != 0 {
        return Some(id);
    }
    let mut parts = urn.split(':');
    if parts.next() == Some("soundcloud")
        && parts.next() == Some(kind)
        && let Some(id) = parts.next().and_then(|value| value.parse::<u64>().ok())
        && id != 0
        && parts.next().is_none()
    {
        return Some(id);
    }
    None
}

fn nonempty<'a>(preferred: &'a str, fallback: &'a str) -> &'a str {
    if preferred.trim().is_empty() {
        fallback
    } else {
        preferred
    }
}
