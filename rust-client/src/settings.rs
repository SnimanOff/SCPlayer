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
            let name = if cfg!(windows) {
                "sc-player.exe"
            } else {
                "sc-player"
            };
            let sibling = exe.with_file_name(name);
            if sibling.is_file() && sibling != exe {
                cfg.login_helper = sibling;
            }
        }
        Ok(cfg)
    }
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
        bail!("Укажите путь к Go-версии SC Player в SC_PLAYER_LOGIN_HELPER и перезапустите плеер");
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
    if output.status.code() == Some(3) {
        return Ok(None);
    }
    if !output.status.success() || output.stdout.len() > 512 {
        bail!("Не удалось получить сессию SoundCloud");
    }
    let token = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    Ok(Some(token))
}
