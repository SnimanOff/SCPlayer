use super::*;

use anyhow::Context;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

const OLD_ID: &str = "00000000000000000000000000000000";
const NEW_ID: &str = "11111111111111111111111111111111";

struct Exchange {
    target: String,
    status: u16,
    body: &'static str,
    authorization: Option<&'static str>,
}

impl Exchange {
    fn new(target: impl Into<String>, status: u16, body: &'static str) -> Self {
        Self {
            target: target.into(),
            status,
            body,
            authorization: None,
        }
    }
}

async fn fixture(
    requests: Vec<Exchange>,
    token: Option<String>,
) -> Result<(Client, tempfile::TempDir, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = Url::parse(&format!("http://{}/", listener.local_addr()?))?;
    let cache = tempfile::tempdir()?;
    std::fs::write(cache.path().join("client_id"), OLD_ID)?;
    let mut client = Client::new(cache.path().to_owned(), token)?;
    let transport = Arc::get_mut(&mut client.shared).expect("fixture owns transport");
    transport.api = base.clone();
    transport.home = base;
    let server = tokio::spawn(async move {
        for expected in requests {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line.trim(), format!("GET {} HTTP/1.1", expected.target));
            let mut authorization = None;
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("authorization")
                {
                    authorization = Some(value.trim().to_owned());
                }
            }
            assert_eq!(authorization.as_deref(), expected.authorization);
            let reply = format!(
                "HTTP/1.1 {} Test\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                expected.status,
                expected.body.len(),
                expected.body,
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    Ok((client, cache, server))
}

#[tokio::test]
async fn rotates_client_id_and_preserves_pagination() -> Result<()> {
    let (client, cache, server) = fixture(
        vec![
            Exchange::new(format!("/search/tracks?limit=30&linked_partitioning=1&q=A+%26+B&client_id={OLD_ID}"), 401, "{}"),
            Exchange::new("/", 200, r#"{"hydratable":"apiClient","data":{"id":"11111111111111111111111111111111"}}"#),
            Exchange::new(format!("/search/tracks?limit=30&linked_partitioning=1&q=A+%26+B&client_id={NEW_ID}"), 200,
                r#"{"collection":[{"id":1,"title":"First","artwork_url":null}],"next_href":"/search/tracks?cursor=abc&client_id=outdated"}"#),
            Exchange::new(format!("/search/tracks?cursor=abc&client_id={NEW_ID}"), 200,
                r#"[{"id":2,"title":"Second"}]"#),
        ], None,
    ).await?;
    let page = client.search(" A & B ", None).await?;
    assert_eq!(page.collection[0].title, "First");
    let second = client.search("", page.next_href.as_deref()).await?;
    assert_eq!(second.collection[0].title, "Second");
    assert!(second.next_href.is_none());
    assert_eq!(
        std::fs::read_to_string(cache.path().join("client_id"))?,
        NEW_ID
    );
    server.await?;
    assert!(
        client
            .search("", Some("https://example.com/next"))
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn completes_playlist_without_refetching_repeated_ids() -> Result<()> {
    let (client, _cache, server) = fixture(
        vec![
            Exchange::new(
                format!("/playlists/7?representation=full&client_id={OLD_ID}"),
                200,
                r#"{"tracks":[{"id":42},{"id":1,"title":"Complete"},{"id":42},{"id":8}]}"#,
            ),
            Exchange::new(
                format!("/tracks?ids=42%2C8&client_id={OLD_ID}"),
                200,
                r#"[{"id":42,"title":"Hydrated","publisher_metadata":null}]"#,
            ),
        ],
        None,
    )
    .await?;
    let tracks = client.playlist_tracks("7").await?;
    assert_eq!(
        tracks.iter().map(Track::key).collect::<Vec<_>>(),
        ["42", "1", "42"]
    );
    server.await?;
    Ok(())
}

#[tokio::test]
async fn expired_session_allows_anonymous_search_but_not_private_access() -> Result<()> {
    let token = "fixture-account-token";
    let mut first = Exchange::new(format!("/me?client_id={OLD_ID}"), 401, "{}");
    let mut second = Exchange::new(format!("/me?client_id={NEW_ID}"), 401, "{}");
    first.authorization = Some("OAuth fixture-account-token");
    second.authorization = first.authorization;
    let (client, _cache, server) = fixture(
        vec![
            first,
            Exchange::new(
                "/",
                200,
                r#"{"hydratable":"apiClient","data":{"id":"11111111111111111111111111111111"}}"#,
            ),
            second,
            Exchange::new(
                format!(
                    "/search/tracks?limit=30&linked_partitioning=1&q=public&client_id={NEW_ID}"
                ),
                200,
                r#"{"collection":[]}"#,
            ),
        ],
        Some(token.to_owned()),
    )
    .await?;
    assert!(matches!(client.me().await, Err(err) if err.is::<AccountExpired>()));
    assert!(matches!(client.likes(None).await, Err(err) if err.is::<AccountExpired>()));
    assert!(client.search("public", None).await?.collection.is_empty());
    server.await?;
    Ok(())
}

#[tokio::test]
async fn resolves_modern_media_url_and_respects_blocked_tracks() -> Result<()> {
    let (client, _cache, server) = fixture(
        vec![
            Exchange::new(
                format!("/tracks/12?client_id={OLD_ID}"),
                200,
                r#"{"id":12,"title":"Blocked after hydration","policy":"BLOCK"}"#,
            ),
            Exchange::new(
                format!("/media?quality=aac&track_authorization=trackAuth&client_id={OLD_ID}"),
                200,
                r#"{"url":"https://playback.media-streaming.soundcloud.cloud/test.m3u8"}"#,
            ),
        ],
        None,
    )
    .await?;
    let blocked = serde_json::from_str::<Track>(r#"{"id":12}"#)?;
    assert!(client.stream(&blocked).await.is_err());
    let playable = serde_json::from_str::<Track>(
        r#"{
        "id":13, "track_authorization":"trackAuth", "media":{"transcodings":[{
            "url":"/media?quality=aac", "preset":"aac_0_1", "format":{"protocol":"hls"}
        }]}
    }"#,
    )?;
    assert_eq!(
        client.stream(&playable).await?,
        "https://playback.media-streaming.soundcloud.cloud/test.m3u8"
    );
    assert!(media_url("https://soundcloud.cloud.example.com/test.m3u8").is_err());
    server.await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires network access to public SoundCloud endpoints"]
async fn live_soundcloud_anonymous() -> Result<()> {
    let cache = tempfile::tempdir()?;
    let client = Client::new(cache.path().to_owned(), None)?;
    let first = client.search("ambient", None).await?;
    let next = first
        .next_href
        .as_deref()
        .context("missing SoundCloud search cursor")?;
    assert!(
        !client
            .search("ambient", Some(next))
            .await?
            .collection
            .is_empty()
    );

    let track = first
        .collection
        .iter()
        .find(|track| !track.is_blocked() && !track.is_preview())
        .context("no public full-length track in SoundCloud search response")?;
    client.stream(track).await?;
    client.related(&track.key(), None).await?;
    let artwork = first
        .collection
        .iter()
        .find(|track| !track.cover_url().is_empty())
        .context("no public cover art in SoundCloud search response")?;
    let bytes = client.artwork(artwork.cover_url()).await?;
    assert!(image::guess_format(&bytes).is_ok());
    assert!(!client.mixes().await?.is_empty());
    Ok(())
}
