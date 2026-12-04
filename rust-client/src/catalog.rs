use std::sync::Arc;

use anyhow::Result;

use crate::soundcloud::{Client, Mix, Page, Playlist, Track};

#[derive(Clone, Copy, PartialEq)]
pub enum Section {
    Search,
    Mixes,
    Related,
    Playlists,
    Likes,
    Feed,
}

impl Section {
    pub fn label(self) -> &'static str {
        match self {
            Self::Search => "Поиск",
            Self::Mixes => "Подборки",
            Self::Related => "Похожие",
            Self::Playlists => "Плейлисты",
            Self::Likes => "Лайки",
            Self::Feed => "Лента",
        }
    }

    pub fn requires_login(self) -> bool {
        matches!(self, Self::Playlists | Self::Likes | Self::Feed)
    }
}

#[derive(Clone)]
pub enum Request {
    Section(Section, String),
    Playlist(Playlist),
    Mix(Mix),
}

pub enum Rows {
    Tracks(Arc<Vec<Track>>),
    Playlists(Vec<Playlist>),
    Mixes(Vec<(String, Mix)>),
}

pub struct Results {
    pub rows: Rows,
    pub next: Option<String>,
}

impl Results {
    pub fn append(&mut self, more: Self) {
        match (&mut self.rows, more.rows) {
            (Rows::Tracks(tracks), Rows::Tracks(additional)) => {
                Arc::make_mut(tracks).extend(Arc::unwrap_or_clone(additional));
            }
            (Rows::Playlists(playlists), Rows::Playlists(additional)) => {
                playlists.extend(additional)
            }
            _ => return,
        }
        self.next = more.next;
    }

    fn tracks(page: Page<Track>) -> Self {
        Self {
            rows: Rows::Tracks(Arc::new(page.collection)),
            next: page.next_href,
        }
    }

    fn track_list(collection: Vec<Track>) -> Self {
        Self {
            rows: Rows::Tracks(Arc::new(collection)),
            next: None,
        }
    }
}

pub async fn fetch(client: Client, request: Request, next: Option<&str>) -> Result<Results> {
    Ok(match request {
        Request::Section(Section::Search, query) => {
            Results::tracks(client.search(&query, next).await?)
        }
        Request::Section(Section::Related, key) => {
            Results::tracks(client.related(&key, next).await?)
        }
        Request::Section(Section::Likes, _) => Results::tracks(client.likes(next).await?),
        Request::Section(Section::Feed, _) => Results::tracks(client.feed(next).await?),
        Request::Section(Section::Playlists, _) => {
            let page = client.playlists(next).await?;
            Results {
                rows: Rows::Playlists(page.collection),
                next: page.next_href,
            }
        }
        Request::Section(Section::Mixes, _) => {
            let mixes = client.mixes().await?.into_iter().flat_map(|selection| {
                selection
                    .mixes
                    .into_iter()
                    .map(move |mix| (selection.title.clone(), mix))
            });
            Results {
                rows: Rows::Mixes(mixes.collect()),
                next: None,
            }
        }
        Request::Playlist(playlist) => {
            Results::track_list(client.playlist_tracks(&playlist.key()).await?)
        }
        Request::Mix(mix) => Results::track_list(client.mix_tracks(&mix).await?),
    })
}
