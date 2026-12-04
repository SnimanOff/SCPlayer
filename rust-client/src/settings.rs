use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Config {
    pub discord_client_id: String,
    pub mpv_path: PathBuf,
    pub login_helper: PathBuf,
}

impl Config {
    pub fn load() -> Result<Self> {
        let exe = env::current_exe()?;
        let mut cfg = if let Some(path) = env::var_os("SC_PLAYER_CONFIG").filter(|p| !p.is_empty())
        {
            serde_json::from_slice(
                &fs::read(path).context("Не удалось прочитать SC_PLAYER_CONFIG")?,
            )
            .context("Ошибка в SC_PLAYER_CONFIG")?
        } else {
            match fs::read(exe.with_file_name("sc-player.json")) {
                Ok(bytes) => serde_json::from_slice(&bytes).context("Ошибка в sc-player.json")?,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
                Err(error) => return Err(error).context("Не удалось прочитать sc-player.json"),
            }
        };
        if let Ok(value) = env::var("DISCORD_CLIENT_ID") {
            cfg.discord_client_id = value;
        }
        if let Some(value) = env::var_os("MPV_PATH") {
            cfg.mpv_path = value.into();
        }
        if let Some(value) = env::var_os("SC_PLAYER_LOGIN_HELPER") {
            cfg.login_helper = value.into();
        }
        if cfg.login_helper.as_os_str().is_empty() {
            cfg.login_helper = bundled_login_helper(&exe).unwrap_or_default();
        }
        Ok(cfg)
    }
}

fn bundled_login_helper(exe: &Path) -> Option<PathBuf> {
    ["sc-player-login", "sc-player"]
        .map(|name| exe.with_file_name(format!("{name}{}", env::consts::EXE_SUFFIX)))
        .into_iter()
        .find(|path| path != exe && path.is_file())
}

pub fn directories() -> Result<ProjectDirs> {
    ProjectDirs::from("", "SnimanOff", "SC Player Rust")
        .context("Не удалось определить каталог данных пользователя")
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    pub dark: bool,
    pub volume: f64,
    pub discord: bool,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            dark: true,
            volume: 70.0,
            discord: true,
        }
    }
}

impl Preferences {
    pub fn load(path: &Path) -> Self {
        let mut prefs: Self = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        prefs.volume = prefs.volume.clamp(0.0, 100.0);
        prefs
    }

    pub fn save(self, path: &Path) -> Result<()> {
        let parent = path.parent().context("Настройки требуют каталог")?;
        fs::create_dir_all(parent)?;
        let mut temp = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(temp.as_file_mut(), &self)?;
        temp.as_file_mut().flush()?;
        temp.persist(path)?;
        Ok(())
    }
}

fn credential() -> keyring::Result<keyring::Entry> {
    keyring::Entry::new("sc_player.rust.soundcloud", "web-session")
}

pub fn saved_token() -> Result<Option<String>> {
    match credential().and_then(|entry| entry.get_password()) {
        Ok(token) => Ok(Some(token)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => bail!("Хранилище учётных данных недоступно"),
    }
}

pub fn save_token(token: &str) -> Result<()> {
    credential()
        .and_then(|entry| entry.set_password(token))
        .map_err(|_| anyhow::anyhow!("Хранилище учётных данных недоступно"))
}

pub fn remove_token() -> Result<()> {
    match credential().and_then(|entry| entry.delete_credential()) {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => bail!("Не удалось удалить сессию из хранилища учётных данных"),
    }
}

pub async fn login(helper: PathBuf) -> Result<Option<String>> {
    if helper.as_os_str().is_empty() {
        bail!(
            "Не найден sc-player-login. Распакуйте весь архив плеера или укажите SC_PLAYER_LOGIN_HELPER"
        );
    }
    let output = tokio::time::timeout(
        Duration::from_secs(300),
        tokio::process::Command::new(helper)
            .arg("--soundcloud-login")
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .context("Время входа в SoundCloud истекло")?
    .context("Не удалось открыть окно входа SoundCloud")?;
    login_result(output.status.code(), &output.stdout)
}

fn login_result(code: Option<i32>, stdout: &[u8]) -> Result<Option<String>> {
    match code {
        Some(0) => {}
        Some(3) => return Ok(None),
        #[cfg(windows)]
        Some(4) => bail!(
            "Не удалось открыть WebView2. Распакуйте архив плеера целиком и проверьте установку Microsoft Edge WebView2 Runtime"
        ),
        #[cfg(not(windows))]
        Some(4) => bail!(
            "Не удалось открыть WebKit. Проверьте установку WebKitGTK и доступность графического сеанса"
        ),
        other => bail!(
            "Окно входа SoundCloud завершилось с ошибкой (код {})",
            other.map_or_else(|| "неизвестен".to_owned(), |value| value.to_string())
        ),
    }
    let token = stdout.trim_ascii();
    if !(16..=256).contains(&token.len())
        || stdout.len() > 512
        || !token
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'-')
    {
        bail!("Окно входа вернуло некорректную сессию SoundCloud");
    }
    Ok(Some(std::str::from_utf8(token)?.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_login_helper_and_supports_legacy_installations() {
        let dir = tempfile::tempdir().unwrap();
        let sibling = |name| {
            dir.path()
                .join(format!("{name}{}", env::consts::EXE_SUFFIX))
        };
        let player = sibling("sc-player-rust");
        let old = sibling("sc-player");
        let helper = sibling("sc-player-login");
        assert_eq!(bundled_login_helper(&player), None);
        fs::write(&old, []).unwrap();
        assert_eq!(bundled_login_helper(&old), None);
        assert_eq!(bundled_login_helper(&player), Some(old));
        fs::write(&helper, []).unwrap();
        assert_eq!(bundled_login_helper(&player), Some(helper));
    }

    #[test]
    fn distinguishes_login_cancel_failure_and_valid_response() {
        let sample = "synthetic-token-123";
        assert_eq!(login_result(Some(3), b"").unwrap(), None);
        assert!(login_result(Some(2), sample.as_bytes()).is_err());
        assert!(login_result(Some(0), b"").is_err());
        assert!(login_result(Some(0), b"synthetic-token-123\nmore").is_err());
        assert!(login_result(Some(0), &vec![b'x'; 513]).is_err());
        assert_eq!(
            login_result(Some(0), format!("{sample}\r\n").as_bytes())
                .unwrap()
                .as_deref(),
            Some(sample)
        );
    }
}
