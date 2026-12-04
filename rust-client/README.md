# SC Player на Rust

Компактный настольный клиент SoundCloud для Windows и Linux. Поиск, публичные подборки, похожие треки и воспроизведение доступны без входа. После входа доступны плейлисты, лайки и лента. В плеере есть обложка, очередь с переходом по окончании трека, управление громкостью и перемоткой, светлая и тёмная темы, Discord Rich Presence.

## Сборка и запуск

Нужны Rust 1.88 или новее и [mpv](https://mpv.io/installation/). Поместите mpv в `PATH`, рядом с исполняемым файлом или задайте его путь через `MPV_PATH`. Для Windows можно использовать стандартный Rust toolchain MSVC. На Linux нужны работающие Wayland или X11 и OpenGL/EGL.

```sh
cargo run --manifest-path rust-client/Cargo.toml --release --locked
```

Собранный файл находится в `rust-client/target/release/sc-player-rust` (`.exe` на Windows). На Linux вход также требует пользовательской D-Bus-сессии с работающим Secret Service, например GNOME Keyring.

## Вход

Кнопка «Войти» открывает страницу SoundCloud в отдельном процессе `sc-player-login`. После закрытия окна этот процесс завершается. Клиент проверяет полученную сессию и сохраняет её в Windows Credential Manager или Linux Secret Service. Выход удаляет сохранённую сессию.

В сборках из GitHub Actions распакуйте весь архив в одну папку. В Windows рядом с клиентом должны лежать `sc-player-login.exe` и `WebView2Loader.dll`. Для открытия страницы нужен установленный Microsoft Edge WebView2 Runtime. В Linux окно входа использует WebKitGTK.

При самостоятельной сборке под Windows x64 выполните из корня репозитория в PowerShell (нужны Go и MinGW-w64 с GCC в `PATH`):

```powershell
$env:CGO_ENABLED = "1"
go build -trimpath -ldflags "-s -w -H=windowsgui -extldflags=-static" -o rust-client/target/release/sc-player-login.exe ./cmd/sc-player-login
./scripts/copy-webview2-loader.ps1 -Destination rust-client/target/release
```

Для Linux соберите помощник командой `go build -trimpath -o rust-client/target/release/sc-player-login ./cmd/sc-player-login`. Понадобятся компилятор C++, GTK3 и заголовки WebKitGTK. Для систем с WebKitGTK 4.1 пример настройки pkg-config есть в `.github/workflows/rust-client.yml`.

Для конфигурации поддерживаются `sc-player.json` рядом с программой и `SC_PLAYER_CONFIG` с явным путём. Поля `mpv_path`, `discord_client_id` и `login_helper` можно переопределить переменными `MPV_PATH`, `DISCORD_CLIENT_ID` и `SC_PLAYER_LOGIN_HELPER`. Тема, громкость и переключатель Discord сохраняются отдельно в пользовательских настройках.

Как и Go-клиент, Rust-клиент использует веб-API SoundCloud. Трей, OBS и установщики относятся к Go-версии.

## Реализация и проверки

- В Windows интерфейс рисуется непосредственно в пиксельный буфер окна. Linux использует OpenGL. Оба варианта обновляют окно по событиям.
- Сетевые запросы используют общий пул соединений. Загрузка каталога отменяется при смене раздела, старые результаты не перезаписывают новые. Очередь и каталог ссылаются на общие страницы треков. Кнопка «Загрузить ещё» добавляет страницу, сохраняя исходную очередь и уже загруженные треки в одном экземпляре.
- Списки отрисовывают видимые строки. Кэш хранит до шести обложек размером до 160 × 160 пикселей. Фоновый декодер обрабатывает их по одной.
- HTTP-клиент создаётся при первом запросе. Неактивные соединения в пуле закрываются через 30 секунд.
- mpv запускается при первом воспроизведении и используется повторно между треками. После остановки или конца очереди процесс завершает работу через 8 секунд простоя. Вперёд буферизуется до 4 МиБ аудиоданных, назад — до 2 МиБ.

На одной машине с Windows x64 сравнили предыдущий Rust-клиент (`a66f618`) и версию с программной отрисовкой. Измеряли частную резидентную память (Private Working Set) плеера и его дочернего mpv с открытым окном, выключенным Discord и одним локальным WAV длительностью 12 секунд. Для каждого состояния взяли медиану девяти измерений за три запуска.

| Состояние | Предыдущая сборка | Программная отрисовка |
|---|---:|---:|
| Открытое окно до начала воспроизведения | 48,8 МиБ | 4,8 МиБ |
| Воспроизведение, включая mpv | 67,9 МиБ | 21,1 МиБ |
| После конца трека и выхода mpv | 43,8 МиБ | 5,3 МиБ |

```sh
cargo fmt --manifest-path rust-client/Cargo.toml --check
cargo clippy --manifest-path rust-client/Cargo.toml --locked --all-targets -- -D warnings
cargo test --manifest-path rust-client/Cargo.toml --locked
```

Чтобы проверить IPC с реальным mpv, задайте `SC_PLAYER_MPV_TEST_BINARY` с полным путём к плееру и повторите `cargo test`. Проверка использует локальный звуковой файл и отключённый аудиовыход.
