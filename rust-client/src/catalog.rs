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
    Tracks(Arc<TrackList>),
    Playlists(Vec<Playlist>),
    Mixes(Vec<(String, Mix)>),
}

// A playing queue keeps its original pages when more search results arrive.
#[derive(Clone, Default)]
pub struct TrackList {
    pages: Vec<(usize, Arc<[Track]>)>,
}

impl From<Vec<Track>> for TrackList {
    fn from(tracks: Vec<Track>) -> Self {
        let mut list = Self::default();
        if !tracks.is_empty() {
            list.pages.push((tracks.len(), tracks.into()));
        }
        list
    }
}

impl TrackList {
    pub fn len(&self) -> usize {
        self.pages.last().map_or(0, |(end, _)| *end)
    }

    pub fn get(&self, index: usize) -> Option<&Track> {
        let page = self.pages.partition_point(|(end, _)| *end <= index);
        let (end, tracks) = self.pages.get(page)?;
        tracks.get(index - (end - tracks.len()))
    }

    fn append(&mut self, more: Self) {
        let offset = self.len();
        self.pages.extend(
            more.pages
                .into_iter()
                .map(|(end, tracks)| (offset + end, tracks)),
        );
    }
}

pub struct Results {
    pub rows: Rows,
    pub next: Option<String>,
}

impl Results {
    pub fn append(&mut self, more: Self) {
        match (&mut self.rows, more.rows) {
            (Rows::Tracks(tracks), Rows::Tracks(additional)) => {
                Arc::make_mut(tracks).append(Arc::unwrap_or_clone(additional));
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
            rows: Rows::Tracks(Arc::new(page.collection.into())),
            next: page.next_href,
        }
    }

    fn track_list(collection: Vec<Track>) -> Self {
        Self {
            rows: Rows::Tracks(Arc::new(collection.into())),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pagination_shares_tracks_with_the_playing_queue() {
        let page = |titles: &[&str]| {
            TrackList::from(
                titles
                    .iter()
                    .map(|title| {
                        serde_json::from_value(serde_json::json!({"title": title})).unwrap()
                    })
                    .collect::<Vec<Track>>(),
            )
        };
        let mut results = Arc::new(page(&["one", "two"]));
        let queue = results.clone();
        Arc::make_mut(&mut results).append(page(&[]));
        Arc::make_mut(&mut results).append(page(&["three"]));
        assert_eq!(queue.len(), 2);
        assert!(std::ptr::eq(queue.get(1).unwrap(), results.get(1).unwrap()));
        assert_eq!(results.get(2).unwrap().title, "three");
        assert!(queue.get(2).is_none());
        assert!(results.get(3).is_none());
    }
}
