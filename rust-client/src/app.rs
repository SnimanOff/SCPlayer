use std::{
    collections::VecDeque,
    future::Future,
    io::Cursor,
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::Result;
use egui::{self, RichText};
use tokio::{
    runtime::Handle,
    sync::{Semaphore, watch},
    task::JoinHandle,
};

use crate::{
    catalog::{self, Request, Results, Rows, Section, TrackList},
    mpv::{EventKind, Mpv, Snapshot},
    presence,
    settings::{self, Config, Preferences},
    soundcloud::{AccountExpired, Client, Track},
};

const COVER_CACHE_CAPACITY: usize = 6;
const COVER_PIXELS: u32 = 160;
static COVER_DECODER: Semaphore = Semaphore::const_new(1);

enum Reply {
    Catalog(u64, bool, Result<Results>),
    Stream(u64, Result<String>),
    Cover(String, Option<egui::ColorImage>),
    Account(Result<Option<(Client, String)>>),
    SignedOut(Result<()>),
}

struct Jobs {
    runtime: Handle,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    ctx: egui::Context,
}

impl Jobs {
    fn launch(&self, task: impl Future<Output = Reply> + Send + 'static) -> JoinHandle<()> {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        self.runtime.spawn(async move {
            if tx.send(task.await).is_ok() {
                ctx.request_repaint();
            }
        })
    }
}

pub struct App {
    jobs: Jobs,
    client: Client,
    anonymous: Client,
    mpv: Mpv,
    discord: watch::Sender<presence::Snapshot>,
    discord_status: watch::Receiver<presence::Status>,
    presence_state: Option<(u64, bool, Instant, f64)>,
    prefs: Preferences,
    prefs_path: PathBuf,
    prefs_due: Option<Instant>,
    helper: PathBuf,
    account: Option<String>,
    account_busy: bool,
    account_message: Option<String>,
    query: String,
    section: Section,
    request: Option<Request>,
    results: Option<Results>,
    catalog_id: u64,
    catalog_job: Option<JoinHandle<()>>,
    catalog_error: Option<String>,
    queue: Arc<TrackList>,
    index: Option<usize>,
    playback_id: u64,
    stream_job: Option<JoinHandle<()>>,
    playback_error: Option<String>,
    playing: bool,
    seek_preview: Option<f64>,
    covers: VecDeque<(String, egui::TextureHandle)>,
    cover_job: Option<(String, JoinHandle<()>)>,
    show_queue: bool,
}

impl App {
    pub fn new(ctx: &egui::Context, runtime: Handle) -> Result<Self> {
        let (config, config_error) = match Config::load() {
            Ok(config) => (config, None),
            Err(error) => (Config::default(), Some(error.to_string())),
        };
        let dirs = settings::directories()?;
        let prefs_path = dirs.config_dir().join("preferences.json");
        let prefs = Preferences::load(&prefs_path);
        let ctx = ctx.clone();
        ctx.set_visuals(if prefs.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        });
        let (tx, rx) = mpsc::channel();
        let jobs = Jobs {
            runtime: runtime.clone(),
            tx,
            rx,
            ctx: ctx.clone(),
        };
        let anonymous = Client::new(dirs.cache_dir().into(), None)?;
        let client = anonymous.clone();
        let (discord, discord_status) =
            presence::spawn(config.discord_client_id, prefs.discord, &runtime);
        let mut status_changes = discord_status.clone();
        let status_ctx = ctx.clone();
        runtime.spawn(async move {
            while status_changes.changed().await.is_ok() {
                status_ctx.request_repaint();
            }
        });
        let mpv = Mpv::spawn(
            &runtime,
            Some(config.mpv_path).filter(|p| !p.as_os_str().is_empty()),
            move || {
                ctx.request_repaint();
            },
        );
        let app = Self {
            jobs,
            client,
            anonymous,
            mpv,
            discord,
            discord_status,
            presence_state: None,
            prefs,
            prefs_path,
            prefs_due: None,
            helper: config.login_helper,
            account: None,
            account_busy: true,
            account_message: config_error,
            query: String::new(),
            section: Section::Search,
            request: None,
            results: None,
            catalog_id: 0,
            catalog_job: None,
            catalog_error: None,
            queue: Arc::default(),
            index: None,
            playback_id: 0,
            stream_job: None,
            playback_error: None,
            playing: false,
            seek_preview: None,
            covers: VecDeque::new(),
            cover_job: None,
            show_queue: false,
        };
        let client = app.anonymous.clone();
        app.jobs.launch(async move {
            let result = async {
                if let Some(token) = tokio::task::spawn_blocking(settings::saved_token).await?? {
                    return connect(client, token, false).await.map(Some);
                }
                Ok(None)
            }
            .await;
            Reply::Account(result)
        });
        Ok(app)
    }

    fn login(&mut self) {
        self.account_busy = true;
        self.account_message = None;
        let client = self.anonymous.clone();
        let helper = self.helper.clone();
        self.jobs.launch(async move {
            let result = async {
                if let Some(token) = settings::login(helper).await? {
                    return connect(client, token, true).await.map(Some);
                }
                Ok(None)
            }
            .await;
            Reply::Account(result)
        });
    }

    fn sign_out(&mut self) {
        self.account_busy = true;
        self.account_message = None;
        self.jobs.launch(async {
            let result = match tokio::task::spawn_blocking(settings::remove_token).await {
                Ok(result) => result,
                Err(error) => Err(error.into()),
            };
            Reply::SignedOut(result)
        });
    }

    fn clear_catalog(&mut self) {
        abort(&mut self.catalog_job);
        self.catalog_id = self.catalog_id.wrapping_add(1);
        self.request = None;
        self.results = None;
        self.catalog_error = None;
    }

    fn section(&mut self, section: Section) {
        self.clear_catalog();
        self.section = section;
        let value = match section {
            Section::Search if self.query.trim().is_empty() => return,
            Section::Search => self.query.trim().to_owned(),
            Section::Related => match self.track() {
                Some(track) => track.key(),
                None => return,
            },
            private if private.requires_login() && self.account.is_none() => return,
            _ => String::new(),
        };
        self.open(Request::Section(section, value));
    }

    fn open(&mut self, request: Request) {
        self.clear_catalog();
        self.request = Some(request);
        self.fetch(None);
    }

    fn fetch(&mut self, next: Option<String>) {
        let Some(request) = self.request.clone() else {
            return;
        };
        abort(&mut self.catalog_job);
        self.catalog_id = self.catalog_id.wrapping_add(1);
        self.catalog_error = None;
        let (client, id) = (self.client.clone(), self.catalog_id);
        self.catalog_job = Some(self.jobs.launch(async move {
            let result = catalog::fetch(client, request, next.as_deref()).await;
            Reply::Catalog(id, next.is_some(), result)
        }));
    }

    fn track(&self) -> Option<&Track> {
        self.index.and_then(|index| self.queue.get(index))
    }

    fn load_track(&mut self, index: usize) {
        let queue = self.queue.clone();
        let Some(track) = queue.get(index) else {
            return;
        };
        self.cancel_playback();
        self.index = Some(index);
        self.playing = true;
        let (client, id) = (self.client.clone(), self.playback_id);
        self.load_cover(track.cover_url());
        self.stream_job = Some(self.jobs.launch(async move {
            let track = queue.get(index).expect("selected track in immutable queue");
            Reply::Stream(id, client.stream(track).await)
        }));
    }

    fn cancel_playback(&mut self) {
        abort(&mut self.stream_job);
        self.playback_id = self.playback_id.wrapping_add(1);
        self.playing = false;
        self.playback_error = None;
        self.seek_preview = None;
        self.mpv.stop();
    }

    fn clear_player(&mut self) {
        self.cancel_playback();
        self.index = None;
        self.queue = Arc::default();
        if let Some((_, job)) = self.cover_job.take() {
            job.abort();
        }
    }

    fn load_cover(&mut self, raw_url: &str) {
        if self
            .cover_job
            .as_ref()
            .is_some_and(|(key, _)| key == raw_url)
        {
            return;
        }
        if let Some((_, job)) = self.cover_job.take() {
            job.abort();
        }
        if let Some(index) = self.covers.iter().position(|(key, _)| key == raw_url) {
            if let Some(entry) = self.covers.remove(index) {
                self.covers.push_front(entry);
            }
            return;
        }
        if raw_url.is_empty() {
            return;
        }
        let (client, url) = (self.anonymous.clone(), raw_url.to_owned());
        let key = url.clone();
        let job = self.jobs.launch(async move {
            let image = match client.artwork(&url).await {
                Ok(bytes) => {
                    let permit = COVER_DECODER
                        .acquire()
                        .await
                        .expect("cover decoder is always open");
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        decode_cover(bytes)
                    })
                    .await
                    .ok()
                    .flatten()
                }
                Err(_) => None,
            };
            Reply::Cover(url, image)
        });
        self.cover_job = Some((key, job));
    }

    fn previous(&mut self, snapshot: &Snapshot) {
        if self.playing
            && snapshot.generation == self.playback_id
            && snapshot.loaded
            && snapshot.position > 3.0
        {
            self.mpv.seek(0.0);
        } else if let Some(index) = self.index.and_then(|index| index.checked_sub(1)) {
            self.load_track(index);
        }
    }

    fn next(&mut self) -> bool {
        if let Some(index) = self.index.filter(|index| index + 1 < self.queue.len()) {
            self.load_track(index + 1);
            return true;
        }
        false
    }

    fn error_text(&mut self, error: anyhow::Error) -> String {
        if error.is::<AccountExpired>() && self.account.is_some() && !self.account_busy {
            self.sign_out();
        }
        error.to_string()
    }

    fn process_replies(&mut self) {
        while let Ok(reply) = self.jobs.rx.try_recv() {
            match reply {
                Reply::Catalog(id, append, result) if id == self.catalog_id => {
                    self.catalog_job = None;
                    match result {
                        Ok(rows) => match &mut self.results {
                            Some(existing) if append => existing.append(rows),
                            _ => self.results = Some(rows),
                        },
                        Err(error) => self.catalog_error = Some(self.error_text(error)),
                    }
                }
                Reply::Stream(id, result) if id == self.playback_id => {
                    self.stream_job = None;
                    match result {
                        Ok(url) => self.mpv.load(id, url, self.prefs.volume),
                        Err(error) => {
                            self.playing = false;
                            self.playback_error = Some(self.error_text(error));
                        }
                    }
                }
                Reply::Cover(key, image)
                    if self
                        .cover_job
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == &key) =>
                {
                    self.cover_job = None;
                    if let Some(image) = image {
                        let texture = self.jobs.ctx.load_texture(
                            "Обложка",
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        self.covers.push_front((key, texture));
                        self.covers.truncate(COVER_CACHE_CAPACITY);
                    }
                }
                Reply::Account(result) => {
                    self.account_busy = false;
                    match result {
                        Ok(Some((client, username))) => {
                            self.client = client;
                            self.account = Some(username);
                            if self.section.requires_login() {
                                self.section(self.section);
                            }
                        }
                        Err(error) => self.account_message = Some(error.to_string()),
                        Ok(None) => {}
                    }
                }
                Reply::SignedOut(result) => {
                    self.account_busy = false;
                    match result {
                        Ok(()) => {
                            self.client = self.anonymous.clone();
                            self.account = None;
                            self.clear_player();
                            self.section(self.section);
                        }
                        Err(error) => self.account_message = Some(error.to_string()),
                    }
                }
                _ => {}
            }
        }
        while let Some(event) = self.mpv.try_event() {
            if event.generation != self.playback_id {
                continue;
            }
            match event.kind {
                EventKind::Ended => {
                    if !self.next() {
                        self.playing = false;
                    }
                }
                EventKind::Error(text) => {
                    self.playing = false;
                    self.playback_error = Some(text);
                }
            }
        }
    }

    fn presence(&mut self, state: &Snapshot) {
        let signature = (self.playing && state.loaded && state.generation == self.playback_id)
            .then(|| {
                (
                    self.playback_id,
                    state.paused || state.buffering,
                    Instant::now(),
                    state.position,
                )
            });
        let changed = match (self.presence_state, signature) {
            (Some((id, paused, sent, position)), Some((new_id, new_paused, _, new_position))) => {
                let expected_position = if paused {
                    position
                } else {
                    position + sent.elapsed().as_secs_f64()
                };
                id != new_id
                    || paused != new_paused
                    || (expected_position - new_position).abs() > 2.0
            }
            (old, new) => old != new,
        };
        let enabled = self.prefs.discord;
        if !changed && self.discord.borrow().enabled == enabled {
            return;
        }
        self.presence_state = signature;
        let track = if enabled && signature.is_some() {
            self.track().map(|track| presence::Track {
                title: track.title.clone(),
                author: track.creator().to_owned(),
                artwork_url: track.cover_url().to_owned(),
                permalink_url: track.permalink_url.clone(),
                position: state.position,
                duration: state.duration,
                paused: state.paused || state.buffering,
            })
        } else {
            None
        };
        self.discord
            .send_replace(presence::Snapshot { enabled, track });
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("SC Player");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let theme = if self.prefs.dark {
                    "Светлая"
                } else {
                    "Тёмная"
                };
                if ui.button(theme).clicked() {
                    self.prefs.dark = !self.prefs.dark;
                    ui.ctx().set_visuals(if self.prefs.dark {
                        egui::Visuals::dark()
                    } else {
                        egui::Visuals::light()
                    });
                }
                if self.account_busy {
                    ui.spinner();
                } else if let Some(username) = &self.account {
                    if ui.button("Выйти").on_hover_text(username).clicked() {
                        self.sign_out();
                    }
                } else if ui.button("Войти").clicked() {
                    self.login();
                }
            });
        });
        if let Some(message) = &self.account_message {
            ui.small(message);
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let input = ui.add_sized(
                [ui.available_width() - 70.0, 27.0],
                egui::TextEdit::singleline(&mut self.query).hint_text("Искать треки в SoundCloud"),
            );
            let enter = input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if ui.button("Найти").clicked() || enter {
                self.section(Section::Search);
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for section in [
                Section::Search,
                Section::Mixes,
                Section::Related,
                Section::Playlists,
                Section::Likes,
                Section::Feed,
            ] {
                if ui
                    .selectable_label(self.section == section, section.label())
                    .clicked()
                {
                    self.show_queue = false;
                    self.section(section);
                }
            }
        });
    }

    fn player(&mut self, ui: &mut egui::Ui, state: &Snapshot) {
        let active = self.playing && state.generation == self.playback_id && state.loaded;
        let loading = self.playing && (!active || state.buffering);
        ui.horizontal(|ui| {
            let cover = self
                .track()
                .and_then(|track| self.covers.iter().find(|(key, _)| key == track.cover_url()));
            if let Some((_, texture)) = cover {
                ui.add(egui::Image::new(texture).fit_to_exact_size(egui::vec2(54.0, 54.0)));
            }
            ui.vertical(|ui| {
                if let Some(track) = self.track() {
                    ui.add(egui::Label::new(RichText::new(&track.title).strong()).truncate())
                        .on_hover_text(&track.title);
                    ui.add(egui::Label::new(track.creator()).truncate());
                    if let Ok(url) = url::Url::parse(&track.permalink_url)
                        && url.scheme() == "https"
                        && matches!(
                            url.host_str(),
                            Some("soundcloud.com" | "www.soundcloud.com")
                        )
                    {
                        ui.hyperlink_to("Открыть в SoundCloud", url.as_str());
                    }
                } else {
                    ui.label("Выберите трек для воспроизведения");
                }
            });
        });
        if loading {
            ui.small("Загрузка аудио…");
        }
        if let Some(error) = &self.playback_error {
            ui.small(error);
        }

        let duration = if active && state.duration > 0.0 {
            state.duration
        } else {
            self.track()
                .map_or(0.0, |track| track.duration as f64 / 1000.0)
        };
        let mut position = self
            .seek_preview
            .unwrap_or(if active { state.position } else { 0.0 });
        ui.horizontal(|ui| {
            ui.spacing_mut().slider_width = (ui.available_width() - 100.0).max(100.0);
            let response = ui.add_enabled(
                active && duration > 0.0,
                egui::Slider::new(&mut position, 0.0..=duration)
                    .show_value(false)
                    .trailing_fill(true),
            );
            if response.dragged() {
                self.seek_preview = Some(position);
            } else if response.drag_stopped() || response.changed() {
                self.mpv.seek(position);
                self.seek_preview = None;
            }
            ui.small(format!(
                "{} / {}",
                time_label(position),
                time_label(duration)
            ));
        });
        ui.horizontal_wrapped(|ui| {
            let has_track = self.index.is_some();
            if ui
                .add_enabled(has_track, egui::Button::new("Назад"))
                .clicked()
            {
                self.previous(state);
            }
            let label = if active && !state.paused {
                "Пауза"
            } else {
                "Играть"
            };
            if ui
                .add_enabled(
                    has_track && (!self.playing || active),
                    egui::Button::new(label),
                )
                .clicked()
            {
                if active {
                    self.mpv.pause(!state.paused);
                } else if let Some(index) = self.index {
                    self.load_track(index);
                }
            }
            if ui
                .add_enabled(
                    self.index.is_some_and(|index| index + 1 < self.queue.len()),
                    egui::Button::new("Далее"),
                )
                .clicked()
            {
                self.next();
            }
            ui.toggle_value(&mut self.show_queue, "Очередь");
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().slider_width = 88.0;
            if ui
                .add(
                    egui::Slider::new(&mut self.prefs.volume, 0.0..=100.0)
                        .step_by(1.0)
                        .suffix(" %")
                        .text("Громкость"),
                )
                .changed()
            {
                self.mpv.volume(self.prefs.volume);
            }
            ui.checkbox(&mut self.prefs.discord, "Discord")
                .on_hover_text(self.discord_status.borrow().label());
        });
    }

    fn browser(&mut self, ui: &mut egui::Ui) {
        if self.show_queue {
            ui.heading("Очередь");
            if let Some(index) = track_rows(ui, "queue", &self.queue, self.index) {
                self.load_track(index);
            }
            return;
        }
        match &self.request {
            Some(Request::Playlist(playlist)) => {
                let title = playlist.title.clone();
                ui.horizontal(|ui| {
                    if ui.button("Назад").clicked() {
                        self.section(Section::Playlists);
                    }
                    ui.add(egui::Label::new(RichText::new(title).strong()).truncate());
                });
            }
            Some(Request::Mix(mix)) => {
                let title = mix.title.clone();
                ui.horizontal(|ui| {
                    if ui.button("Назад").clicked() {
                        self.section(Section::Mixes);
                    }
                    ui.add(egui::Label::new(RichText::new(title).strong()).truncate());
                });
            }
            _ => {}
        }
        if self.catalog_job.is_some() {
            ui.spinner();
        }
        if let Some(error) = &self.catalog_error {
            ui.label(error);
        }
        let Some(results) = &self.results else {
            if self.request.is_none() {
                let hint = if self.section.requires_login() {
                    "Войдите в SoundCloud, чтобы открыть этот раздел"
                } else if self.section == Section::Related {
                    "Выберите трек, чтобы найти похожие"
                } else {
                    "Введите название трека или имя исполнителя"
                };
                ui.label(hint);
            } else if self.catalog_error.is_some() && ui.button("Повторить").clicked() {
                self.fetch(None);
            }
            return;
        };
        if let Some(next) = &results.next {
            let next = next.clone();
            if ui
                .add_enabled(
                    self.catalog_job.is_none(),
                    egui::Button::new("Загрузить ещё"),
                )
                .clicked()
            {
                self.fetch(Some(next));
            }
        }
        let results = self.results.as_ref().expect("results present");
        match &results.rows {
            Rows::Tracks(tracks) => {
                let playing = if Arc::ptr_eq(&self.queue, tracks) {
                    self.index
                } else {
                    None
                };
                if let Some(index) = track_rows(ui, "tracks", tracks, playing) {
                    self.queue = tracks.clone();
                    self.load_track(index);
                }
            }
            Rows::Playlists(playlists) => {
                if let Some(index) = rows(ui, "playlists", playlists.len(), |index| {
                    let playlist = &playlists[index];
                    format!("{}  ·  {}", playlist.title, playlist.track_count)
                }) {
                    self.open(Request::Playlist(playlists[index].clone()));
                }
            }
            Rows::Mixes(mixes) => {
                if let Some(index) = rows(ui, "mixes", mixes.len(), |index| {
                    let (section, mix) = &mixes[index];
                    format!("{}  ·  {}", mix.title, section)
                }) {
                    self.open(Request::Mix(mixes[index].1.clone()));
                }
            }
        }
    }

    pub fn render(&mut self, ctx: &egui::Context) {
        self.process_replies();
        let snapshot = self.mpv.snapshot();
        let prefs = self.prefs;
        egui::TopBottomPanel::top("navigation").show(ctx, |ui| self.header(ui));
        egui::TopBottomPanel::bottom("player").show(ctx, |ui| self.player(ui, &snapshot));
        egui::CentralPanel::default().show(ctx, |ui| self.browser(ui));
        self.presence(&snapshot);
        if self.prefs != prefs {
            self.prefs_due = Some(Instant::now() + Duration::from_millis(300));
        }
        if let Some(due) = self.prefs_due {
            let remaining = due.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.prefs_due = None;
                if let Err(error) = self.prefs.save(&self.prefs_path) {
                    self.account_message = Some(format!("Не удалось сохранить настройки: {error}"));
                    ctx.request_repaint();
                }
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
    }
}

#[cfg(not(windows))]
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.render(ctx);
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if self.prefs_due.is_some() {
            let _ = self.prefs.save(&self.prefs_path);
        }
    }
}

async fn connect(anonymous: Client, token: String, persist: bool) -> Result<(Client, String)> {
    let client = anonymous.with_token(Some(token.clone()))?;
    let user = client.me().await?;
    if persist {
        tokio::task::spawn_blocking(move || settings::save_token(&token)).await??;
    }
    Ok((client, user.display_name().to_owned()))
}

fn abort(task: &mut Option<JoinHandle<()>>) {
    if let Some(task) = task.take() {
        task.abort();
    }
}

fn decode_cover(bytes: Vec<u8>) -> Option<egui::ColorImage> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(72 * 1024 * 1024);
    reader.limits(limits);
    let artwork = reader
        .decode()
        .ok()?
        .thumbnail(COVER_PIXELS, COVER_PIXELS)
        .into_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [artwork.width() as usize, artwork.height() as usize],
        artwork.as_raw(),
    ))
}

fn time_label(seconds: f64) -> String {
    let value = seconds.max(0.0) as u64;
    format!("{}:{:02}", value / 60, value % 60)
}

fn track_rows(
    ui: &mut egui::Ui,
    id: &str,
    tracks: &TrackList,
    playing: Option<usize>,
) -> Option<usize> {
    rows(ui, id, tracks.len(), |index| {
        let track = tracks.get(index).expect("visible row in track list");
        let marker = if playing == Some(index) { "▶ " } else { "" };
        format!(
            "{}  ·  {marker}{}  ·  {}",
            time_label(track.duration as f64 / 1000.0),
            track.title,
            track.creator()
        )
    })
}

fn rows(
    ui: &mut egui::Ui,
    id: &str,
    count: usize,
    title: impl Fn(usize) -> String,
) -> Option<usize> {
    if count == 0 {
        ui.label("Здесь пока пусто");
    }
    let mut selected = None;
    egui::ScrollArea::vertical()
        .id_salt(id)
        .auto_shrink([false, false])
        .show_rows(ui, 27.0, count, |ui, range| {
            for index in range {
                let title = title(index);
                let button = egui::Button::new(&title).truncate();
                if ui
                    .add_sized([ui.available_width(), 27.0], button)
                    .on_hover_text(title)
                    .clicked()
                {
                    selected = Some(index);
                }
            }
        });
    selected
}
