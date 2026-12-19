// Состояние приложения: экраны, горячие клавиши, события net, чат.
//
// Повторяет функциональность пользовательского звена Discord без излишеств:
//   Ежатка звона screen         ↔  VoiceConnection states (waiting/waiting…)
//   Принять/Отклонить звонок     ↔  согласие на звонок
//   M/D, громкости, [ ]          ↔  setSelfMute/setSelfDeafen/setInputVolume/setLocalVolume
//   Текст поверх звонка          ↔  переписка (DM)
//   Настройки сохраняются сразу  ↔  appSettings.set (см. config.rs)

use crate::action::{Action, Focus, Overlay, Pane};
use crate::chat_links::{Hit, OpenTarget, TextSelection};
use crate::transfer::{TransferStatus, TransferUpdate};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::Event;
use tokio::sync::mpsc;

use crate::audio::{AudioEngine, DeviceList};
use crate::config::{Config, MicMode};
use crate::net::{NetCmd, NetEvent, Session, Start};
use crate::proto::REASON_HANGUP;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Home,
    Connect,
    HostWait,
    Incoming,
    Call,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Host,
    Joiner,
}

pub struct PeerInfo {
    pub name: String,
    pub addr: String,
    pub rtt: Option<u16>,
    pub mute_mic: bool,
    pub deaf: bool,
    pub speaking: bool,
    /// уровень входа собеседника (из Status), 0..100%
    pub level: u8,
    pub status_known: bool,
    pub avatar_custom: bool,
    pub avatar: Arc<crate::avatar::Avatar>,
}

/// status для своих сообщений: 0 напоследок, 1 доставлено, 2 не доставлено
#[derive(serde::Serialize, serde::Deserialize, Hash)]
pub struct ChatLine {
    pub mine: bool,
    pub name: String,
    pub text: String,
    /// 0 напоследок, 1 доставлено, 2 не доставлено, 3 без статуса
    pub status: u8,
    #[serde(default)]
    pub attachment: Option<TransferUpdate>,
}
pub struct DevPick {
    pub input: bool,
    pub idx: usize, // 0 = «(по умолчанию)»
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ChatGeometry {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub content_width: u16,
    pub start_row: usize,
}

/// настройки: стабильный идентификатор поля, не его позиция на экране
pub const ROW_NAME: usize = 0;
pub const ROW_PORT: usize = 1;
pub const ROW_GAIN_IN: usize = 2;
pub const ROW_GAIN_PEER: usize = 3;
pub const ROW_MIC_MODE: usize = 4;
pub const ROW_VAD: usize = 5;
pub const ROW_GATE: usize = 6;
pub const ROW_IN_DEV: usize = 7;
pub const ROW_OUT_DEV: usize = 8;
pub const ROW_ECHO: usize = 9;
pub const ROW_SERVER: usize = 10;
pub const ROW_AUTO_GAIN: usize = 11;
pub const ROW_FILTER: usize = 12;
pub const ROW_DENOISE: usize = 13;
pub const ROW_DOWNLOAD: usize = 14;
pub const ROW_AUTO_UPDATE: usize = 15;
pub const ROW_AVATAR: usize = 16;
pub const ROW_AVATAR_STYLE: usize = 17;
pub const ROW_AVATAR_CLEAR: usize = 18;
pub const ROW_AVATAR_RESOLUTION: usize = 19;
pub const ROW_AVATAR_ROUND: usize = 20;
pub const ROW_MEDIA_VIEW: usize = 21;
pub const ROW_CLIPBOARD: usize = 22;
pub const SETTINGS_ROWS: usize = 23;
pub const SETTINGS_SECTIONS: &[(&str, &[usize])] = &[
    (
        "Профиль и аватарка",
        &[
            ROW_NAME,
            ROW_AVATAR,
            ROW_AVATAR_STYLE,
            ROW_AVATAR_RESOLUTION,
            ROW_AVATAR_ROUND,
            ROW_AVATAR_CLEAR,
        ],
    ),
    ("Подключение", &[ROW_SERVER, ROW_PORT]),
    (
        "Микрофон и звук",
        &[
            ROW_IN_DEV,
            ROW_OUT_DEV,
            ROW_GAIN_IN,
            ROW_GAIN_PEER,
            ROW_MIC_MODE,
            ROW_VAD,
            ROW_GATE,
            ROW_AUTO_GAIN,
            ROW_FILTER,
            ROW_DENOISE,
            ROW_ECHO,
        ],
    ),
    (
        "Файлы и просмотр",
        &[ROW_DOWNLOAD, ROW_CLIPBOARD, ROW_MEDIA_VIEW],
    ),
    ("Обновления", &[ROW_AUTO_UPDATE]),
];

const PENDING_TIMEOUT: Duration = Duration::from_secs(8);
pub const DIAL_MAX_TXT: &str = "60";
/// Input buffer ceiling for long messages; larger payloads are sent as files.
pub const LONG_TEXT_MAX: usize = 1024 * 1024;

pub struct App {
    pub cfg: Config,
    pub avatar: Arc<crate::avatar::Avatar>,
    avatar_load: Option<
        std::sync::mpsc::Receiver<
            Result<(crate::avatar::Avatar, crate::avatar::Avatar, String), String>,
        >,
    >,
    pub engine: Arc<AudioEngine>,
    pub devices: DeviceList,
    pub mode: Option<Mode>,
    pub screen: Screen,
    pub session: Option<Session>,
    pub peer: Option<PeerInfo>,
    pub group_room: Option<String>,
    pub group_peers: Vec<crate::group::Participant>,
    pub incoming: Option<(String, String)>,
    pub status: String,
    pub hint_addrs: Vec<String>,
    pub room_code: Option<String>,
    pub chat: Vec<ChatLine>,
    /// файл истории прошлого чата (per-peer), Some только в звонке
    pub peer_file: Option<String>,
    pub input: String,
    pub input_cursor: usize,
    pub chat_selected: Option<usize>,
    pub focus: Focus,
    pub home_sel: usize,
    pub call_sel: usize,
    pub host_sel: usize,
    pub overlay: Option<Overlay>,
    pub media: Option<crate::media::Viewer>,
    clipboard_result: Option<std::sync::mpsc::Receiver<Result<crate::clipboard::Input, String>>>,
    clipboard_files: Vec<tempfile::TempPath>,
    pub log: Vec<String>,
    pub chat_scroll: usize,
    pub chat_view_height: std::cell::Cell<usize>,
    pub text_sel: Option<TextSelection>,
    pub select_dragging: bool,
    pub chat_geometry: std::cell::Cell<ChatGeometry>,
    pub file_input: Option<String>,
    pub file_input_cursor: usize,
    pub chat_hits: RefCell<Vec<Hit>>,
    pub chat_layout: RefCell<Option<crate::chat_links::LayoutCache>>,
    pub chat_targets: RefCell<Vec<OpenTarget>>,
    pub selected_link: Option<usize>,
    open_results: (
        std::sync::mpsc::Sender<Result<(), String>>,
        std::sync::mpsc::Receiver<Result<(), String>>,
    ),
    pub msg_id: u32,
    pending: HashMap<u32, (usize, Instant)>,
    pub settings_sel: usize,
    settings_return: Screen,
    settings_focus: Focus,
    pub dev_pick: Option<DevPick>,
    pub edit: Option<(usize, String)>,
    pub edit_cursor: usize,
    pub conn_input: String,
    pub conn_cursor: usize,
    pub conn_history: Option<usize>,
    conn_history_draft: Option<(String, usize)>,
    pub recent_rooms: Vec<String>,
    recent_rooms_path: Option<std::path::PathBuf>,
    pub toast: Option<(String, Instant)>,
    pub quit: bool,
    update_result: Option<(
        bool,
        std::sync::mpsc::Receiver<Result<Option<String>, String>>,
    )>,
}

impl App {
    pub fn new(cfg: Config, engine: Arc<AudioEngine>) -> App {
        let storage_error = crate::storage::initialize().err();
        let automatic = cfg.auto_update;
        let recent_rooms_path = crate::storage::recent_rooms_path();
        let recent_rooms = crate::storage::load_recent_rooms(&recent_rooms_path);
        let mut app = Self::with_devices(cfg, engine, crate::audio::list_devices());
        app.recent_rooms = recent_rooms;
        app.recent_rooms_path = Some(recent_rooms_path);
        if (!app.cfg.avatar_contained
            || app
                .cfg
                .avatar_original
                .as_ref()
                .is_some_and(|a| !a.is_full()))
            && app.cfg.avatar.is_some()
            && std::path::Path::new(&app.cfg.avatar_file).is_file()
        {
            let path = app.cfg.avatar_file.clone();
            app.load_avatar(&path);
        }
        if let Some(error) = storage_error {
            app.set_toast(format!("перенос истории: {error}"));
        }
        if automatic {
            app.start_update(false);
        }
        app
    }

    #[cfg(test)]
    pub fn for_test(cfg: Config) -> App {
        let (engine, _encoded_rx) = AudioEngine::for_test();
        Self::with_devices(
            cfg,
            engine,
            DeviceList {
                inputs: vec![],
                outputs: vec![],
            },
        )
    }

    fn with_devices(mut cfg: Config, engine: Arc<AudioEngine>, devices: DeviceList) -> App {
        cfg.name = crate::profile::normalize_name(&cfg.name);
        if cfg.name.is_empty() {
            cfg.name = "user".into();
        }
        if !crate::avatar::RESOLUTIONS.contains(&cfg.avatar_resolution) {
            cfg.avatar_resolution = 32;
        }
        let avatar = crate::avatar::display(cfg.avatar.as_ref(), &cfg.name);
        App {
            cfg,
            avatar,
            avatar_load: None,
            engine,
            devices,
            mode: None,
            screen: Screen::Home,
            session: None,
            peer: None,
            group_room: None,
            group_peers: Vec::new(),
            incoming: None,
            status: String::new(),
            hint_addrs: Vec::new(),
            room_code: None,
            chat: Vec::new(),
            peer_file: None,
            input: String::new(),
            input_cursor: 0,
            chat_selected: None,
            focus: Focus::Pane(Pane::Main),
            home_sel: 0,
            call_sel: 0,
            host_sel: 0,
            overlay: None,
            media: None,
            clipboard_result: None,
            clipboard_files: Vec::new(),
            log: Vec::new(),
            chat_scroll: 0,
            chat_view_height: std::cell::Cell::new(0),
            text_sel: None,
            select_dragging: false,
            chat_geometry: std::cell::Cell::new(ChatGeometry::default()),
            file_input: None,
            file_input_cursor: 0,
            chat_hits: RefCell::new(Vec::new()),
            chat_layout: RefCell::new(None),
            chat_targets: RefCell::new(Vec::new()),
            selected_link: None,
            open_results: std::sync::mpsc::channel(),
            msg_id: 0,
            pending: HashMap::new(),
            settings_sel: 0,
            settings_return: Screen::Home,
            settings_focus: Focus::Pane(Pane::Main),
            dev_pick: None,
            edit: None,
            edit_cursor: 0,
            conn_input: String::new(),
            conn_cursor: 0,
            conn_history: None,
            conn_history_draft: None,
            recent_rooms: Vec::new(),
            recent_rooms_path: None,
            toast: None,
            quit: false,
            update_result: None,
        }
    }

    // ── главный тик: события сети + перекачка аудио ─────────────────────────

    pub fn poll(&mut self) {
        if self.overlay != Some(Overlay::Media) {
            self.media = None;
        }
        if let Some(media) = &mut self.media {
            media.poll();
        }
        if let Some(rx) = &self.clipboard_result
            && let Ok(result) = rx.try_recv()
        {
            self.clipboard_result = None;
            match result {
                Ok(crate::clipboard::Input::Text(text)) => self.on_action(Action::Paste(text)),
                Ok(crate::clipboard::Input::Image(path)) if self.screen == Screen::Call => {
                    if std::env::var("RM_DEBUG").ok().as_deref() == Some("1") {
                        eprintln!("[clipboard] image {}", path.display());
                    }
                    self.engine.params.set_ptt_active(false);
                    self.overlay = None;
                    self.media = None;
                    let path_text = path.display().to_string();
                    self.file_input_cursor = path_text.len();
                    self.file_input = Some(path_text);
                    self.clipboard_files.push(path);
                    self.set_toast(
                        "картинка из буфера · Enter предложить файл · Esc отменить".into(),
                    );
                }
                Ok(crate::clipboard::Input::Image(_)) => {
                    self.set_toast("для вставки картинки вернитесь в звонок".into())
                }
                Err(error) => {
                    remember_me::logging::warn(
                        "clipboard",
                        format_args!("paste failed: {}", remember_me::logging::escape(&error)),
                    );
                    self.set_toast(error)
                }
            }
        }
        if let Some(rx) = &self.avatar_load
            && let Ok(result) = rx.try_recv()
        {
            self.avatar_load = None;
            match result {
                Ok((avatar, original, path)) => {
                    self.cfg.avatar_smooth = avatar.is_full();
                    self.cfg.avatar_resolution = avatar.side() as u16;
                    self.cfg.avatar_original = Some(original);
                    self.cfg.avatar_contained = true;
                    self.cfg.avatar = Some(avatar);
                    self.cfg.avatar_file = path;
                    self.apply_avatar();
                    self.set_toast("аватарка готова · обновлена для участников звонка".into());
                }
                Err(error) => {
                    remember_me::logging::warn(
                        "avatar",
                        format_args!("load failed: {}", remember_me::logging::escape(&error)),
                    );
                    self.set_toast(error)
                }
            }
        }
        if let Some((manual, rx)) = &self.update_result
            && let Ok(result) = rx.try_recv()
        {
            let manual = *manual;
            self.update_result = None;
            match result {
                Ok(Some(message)) => self.set_toast(message),
                Ok(None) if manual => self.set_toast("установлена актуальная сборка".into()),
                Err(error) if manual => {
                    remember_me::logging::warn(
                        "update",
                        format_args!("check failed: {}", remember_me::logging::escape(&error)),
                    );
                    self.set_toast(error)
                }
                Err(error) => remember_me::logging::debug(
                    "update",
                    format_args!("background check failed: {}", remember_me::logging::escape(&error)),
                ),
                _ => {}
            }
        }
        while let Ok(result) = self.open_results.1.try_recv() {
            if let Err(error) = result {
                remember_me::logging::warn(
                    "open",
                    format_args!("{}", remember_me::logging::escape(&error)),
                );
                self.set_toast(error);
            }
        }
        // события net (лежат внутри Session); собираем в буфер, чтобы не
        // конфликтовать с handle_net по &mut self
        let mut inbox: Vec<NetEvent> = Vec::new();
        let mut dead = false;
        if let Some(sess) = &mut self.session {
            loop {
                match sess.events.try_recv() {
                    Ok(ev) => inbox.push(ev),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        dead = true;
                        break;
                    }
                }
            }
        }
        if dead {
            self.session = None;
            self.mode = None;
            self.overlay = None;
            self.engine.params.set_ptt_active(false);
            if self.session_screen() == Screen::Call {
                self.set_session_screen(Screen::Home);
                self.focus = Focus::Pane(Pane::Main);
                self.peer = None;
                self.group_room = None;
                self.group_peers.clear();
                self.chat_selected = None;
            }
        }
        for ev in inbox {
            self.handle_net(ev);
        }
        // «не доставлено» по времени
        let now = Instant::now();
        let mut failed: Vec<(u32, usize)> = Vec::new();
        for (id, (idx, sent)) in self.pending.iter() {
            if now.duration_since(*sent) > PENDING_TIMEOUT {
                failed.push((*id, *idx));
            }
        }
        for (id, idx) in failed {
            self.pending.remove(&id);
            remember_me::logging::warn(
                "chat",
                format_args!("text ack timeout msg_id={id}"),
            );
            if let Some(line) = self.chat.get_mut(idx) {
                line.status = 2;
                self.chat_layout.get_mut().take();
            }
        }
    }

    pub fn send_chat(&mut self) {
        if let Some(path) = self.input.strip_prefix("/file ") {
            let path = path.to_owned();
            self.send_file(&path);
            self.input.clear();
            self.input_cursor = 0;
            return;
        }
        if self.input.is_empty() {
            return;
        }
        if self.input.len() > LONG_TEXT_MAX {
            self.set_toast(format!(
                "текст больше {} КиБ — не помещается в файл сообщения",
                LONG_TEXT_MAX / 1024
            ));
            return;
        }
        if self.input.len() > crate::proto::TEXT_MAX {
            self.send_long_text();
            return;
        }
        let text = std::mem::take(&mut self.input);
        self.input_cursor = 0;
        self.chat_selected = None;
        self.clear_text_selection();
        if text.is_empty() {
            return;
        }
        if self.session.is_none() {
            remember_me::logging::warn(
                "chat",
                format_args!("send dropped: no active session len={}", text.len()),
            );
            self.input = text;
            self.input_cursor = self.input.len();
            self.set_toast("нет активного звонка".into());
            return;
        }
        remember_me::logging::debug(
            "chat",
            format_args!("send text bytes={} msg_id={}", text.len(), self.msg_id + 1),
        );
        let tx = self.session.as_ref().unwrap().cmd_tx.clone();
        self.msg_id += 1;
        let id = self.msg_id;
        let _ = tx.send(NetCmd::Text(text.clone()));
        let idx = self.chat.len();
        self.chat_layout.get_mut().take();
        self.chat.push(ChatLine {
            mine: true,
            name: self.cfg.name.clone(),
            text,
            status: 0,
            attachment: None,
        });
        self.pending.insert(id, (idx, Instant::now()));
        if let Some(k) = self.peer_file.clone() {
            append_chat_log(&k, true, &self.cfg.name, &self.chat[idx].text);
        }
        self.chat_scroll = 0;
    }

    fn send_long_text(&mut self) {
        if self.session.is_none() {
            self.set_toast("нет активного звонка".into());
            return;
        }
        let text = self.input.clone();
        let path = match crate::storage::save_long_message(&text) {
            Ok(path) => path,
            Err(error) => {
                remember_me::logging::error(
                    "chat",
                    format_args!(
                        "long message file failed: {}",
                        remember_me::logging::escape(&error.to_string())
                    ),
                );
                self.set_toast(format!("не удалось создать файл сообщения: {error}"));
                return;
            }
        };
        remember_me::logging::info(
            "chat",
            format_args!(
                "long text as file bytes={} path={}",
                text.len(),
                remember_me::logging::escape(&path.display().to_string())
            ),
        );
        if !self
            .session
            .as_ref()
            .unwrap()
            .send(NetCmd::SendFile(path.clone()))
        {
            self.set_toast("сессия закрыта".into());
            return;
        }
        self.input.clear();
        self.input_cursor = 0;
        self.chat_selected = None;
        self.selected_link = None;
        self.clear_text_selection();
        self.chat_scroll = 0;
    }

    fn send_file(&mut self, path: &str) {
        if path.trim().is_empty() {
            self.set_toast("укажите путь к файлу".into());
            return;
        }
        if let Some(session) = &self.session {
            let path = crate::config::expand_path(path);
            remember_me::logging::info(
                "file",
                format_args!("send request path={}", remember_me::logging::escape(&path.display().to_string())),
            );
            if !session.send(NetCmd::SendFile(path)) {
                remember_me::logging::warn("file", format_args!("send rejected: session closed"));
                self.set_toast("сессия закрыта".into());
            }
        } else {
            remember_me::logging::warn("file", format_args!("send ignored: no session"));
        }
    }
    fn open_link(&mut self, index: usize) {
        let target = self.chat_targets.borrow().get(index).cloned();
        if let Some(target) = target {
            self.selected_link = Some(index);
            self.open_target(target);
        }
    }
    fn open_target(&mut self, target: OpenTarget) {
        if self.cfg.media_in_terminal
            && let OpenTarget::File(path) = &target
            && crate::media::supported(path)
        {
            if std::env::var("RM_DEBUG").ok().as_deref() == Some("1") {
                eprintln!("[media] open {}", path.display());
            }
            self.engine.params.set_ptt_active(false);
            self.media = Some(crate::media::Viewer::new(path.clone()));
            self.overlay = Some(Overlay::Media);
            return;
        }
        self.open_external(target);
    }
    fn open_external(&mut self, target: OpenTarget) {
        let tx = self.open_results.0.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::chat_links::open(target));
        });
    }
    fn interrupt_transfers(&mut self) {
        for line in &mut self.chat {
            if let Some(file) = &mut line.attachment
                && file.active()
            {
                file.status = TransferStatus::Failed("сессия завершена".into());
                self.chat_layout.get_mut().take();
                line.text = file.label();
                if let Some(key) = &self.peer_file {
                    append_file_log(key, line);
                }
            }
        }
    }

    pub fn start_update(&mut self, manual: bool) {
        if self.update_result.is_some() {
            if manual {
                self.set_toast("обновление уже проверяется".into());
            }
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.update_result = Some((manual, rx));
        if manual {
            self.set_toast("скачиваем обновление из GitHub…".into());
        }
        std::thread::spawn(move || {
            let _ = tx.send(crate::update::run());
        });
    }
    fn received_text(&mut self, name: String, text: String) {
        self.clear_text_selection();
        self.chat_layout.get_mut().take();
        self.chat.push(ChatLine {
            mine: false,
            name,
            text,
            status: 3,
            attachment: None,
        });
        let line = self.chat.last().unwrap();
        if let Some(key) = &self.peer_file {
            append_chat_log(key, false, &line.name, &line.text);
        }
        if self.chat_selected.is_none() {
            self.chat_scroll = 0;
        }
    }
    fn handle_net(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::Transfer(update) => {
                if matches!(update.status, TransferStatus::Offered { .. })
                    && std::env::var("RM_DEBUG").ok().as_deref() == Some("1")
                {
                    eprintln!("[file] offer {} id={}", update.name, update.id);
                }
                self.chat_layout.get_mut().take();
                let complete = !update.active();
                let index = self.chat.iter().position(|line| {
                    line.mine == update.sending
                        && line.attachment.as_ref().is_some_and(|file| {
                            file.id == update.id && file.peer_id == update.peer_id
                        })
                });
                let name = if update.sending {
                    self.cfg.name.clone()
                } else {
                    update
                        .peer_name
                        .clone()
                        .or_else(|| self.peer.as_ref().map(|p| p.name.clone()))
                        .unwrap_or_else(|| "собеседник".into())
                };
                let line = ChatLine {
                    mine: update.sending,
                    name,
                    text: update.label(),
                    status: 3,
                    attachment: Some(update.clone()),
                };
                let index = if let Some(i) = index {
                    self.chat[i] = line;
                    i
                } else {
                    self.chat.push(line);
                    self.chat.len() - 1
                };
                if complete && let Some(key) = &self.peer_file {
                    append_file_log(key, &self.chat[index]);
                }
                if update.status == TransferStatus::Complete && !update.sending {
                    self.set_toast(format!(
                        "файл сохранён: {}",
                        update
                            .path
                            .as_ref()
                            .map(|p| p.display().to_string())
                            .unwrap_or_default()
                    ));
                }
            }
            NetEvent::Progress(message) => {
                self.status = message.clone();
                self.push_log(message);
            }
            NetEvent::Waiting { local_addrs } => {
                self.hint_addrs = local_addrs;
                if matches!(self.mode, Some(Mode::Host))
                    && !matches!(self.session_screen(), Screen::Incoming)
                {
                    if self.session_screen() != Screen::Call {
                        self.set_session_screen(Screen::HostWait);
                    }
                }
                self.status = "ожидаю звонок".into();
            }
            NetEvent::RoomCode(code) => {
                self.push_log(format!("код комнаты: {code}"));
                self.room_code = Some(code);
            }
            NetEvent::Joining { attempt, addr } => {
                self.set_session_screen(Screen::Call);
                self.status = if attempt == 0 {
                    format!("восстанавливаю связь с {addr}…")
                } else {
                    format!("дозвон до {addr}: попытка {attempt}/{DIAL_MAX_TXT}")
                };
            }
            NetEvent::CallIncoming { name, addr } => {
                if self.screen == Screen::Settings {
                    self.set_toast(format!(
                        "Входящий звонок от {name}: Esc, затем Enter — принять"
                    ));
                }
                self.incoming = Some((name, addr));
                self.set_session_screen(Screen::Incoming);
            }
            NetEvent::InCall {
                peer_name,
                peer_addr,
            } => {
                // история этого собеседника (у каждого свой файл — тогда в
                // переписке не мелькают чужие/прошлые разговоры)
                self.peer_file = Some(chat_peer_key(&peer_name));
                self.chat_layout.get_mut().take();
                self.chat = load_chat_log(&self.peer_file.clone().unwrap(), &self.cfg.name);
                self.chat_scroll = 0;
                self.chat_selected = None;
                self.clear_text_selection();
                let avatar = crate::avatar::display(None, &peer_name);
                self.call_sel = 1;
                self.peer = Some(PeerInfo {
                    avatar,
                    name: peer_name,
                    addr: peer_addr,
                    rtt: None,
                    mute_mic: false,
                    deaf: false,
                    speaking: false,
                    level: 0,
                    status_known: false,
                    avatar_custom: false,
                });
                self.set_session_screen(Screen::Call);
                self.status = "в звонке".into();
            }
            NetEvent::GroupEntered { room, server } => {
                use sha2::{Digest, Sha256};
                self.interrupt_transfers();
                let suffix = Sha256::digest(format!("{room}@{server}"));
                let key = format!(
                    "group-{room}-{:02x}{:02x}{:02x}{:02x}",
                    suffix[0], suffix[1], suffix[2], suffix[3]
                );
                self.chat_layout.get_mut().take();
                self.chat = load_chat_log(&key, &self.cfg.name);
                self.peer_file = Some(key);
                self.remember_room(&room, &server);
                self.group_room = Some(format!("{room}@{server}"));
                self.group_peers.clear();
                self.chat_selected = None;
                self.clear_text_selection();
                self.peer = None;
                self.pending.clear();
                self.msg_id = 0;
                self.chat_scroll = 0;
                self.set_session_screen(Screen::Call);
                self.status = format!("Комната {room}@{server} · код можно отправить друзьям");
            }
            NetEvent::GroupRoster(peers) => {
                for line in &mut self.chat {
                    if let Some(file) = &mut line.attachment
                        && file.active()
                        && file
                            .peer_id
                            .is_some_and(|id| !peers.iter().any(|p| p.id == id))
                    {
                        file.status = TransferStatus::Failed("участник вышел из комнаты".into());
                        self.chat_layout.get_mut().take();
                        line.text = file.label();
                        if let Some(key) = &self.peer_file {
                            append_file_log(key, line);
                        }
                    }
                }
                if self.group_peers.is_empty()
                    && !peers.is_empty()
                    && self.focus != Focus::Pane(Pane::Side)
                {
                    self.call_sel = 1;
                }
                if self.group_peers.len() != peers.len() {
                    self.push_log(format!("участников в комнате: {}", peers.len() + 1));
                }
                self.group_peers = peers;
                self.call_sel = self
                    .call_sel
                    .min(self.participant_count().saturating_sub(1));
            }
            NetEvent::GroupText { name, text } => self.received_text(name, text),
            NetEvent::Rtt(rtt) => {
                if let Some(p) = self.peer.as_mut() {
                    p.rtt = Some(rtt);
                }
            }
            NetEvent::PeerStatus {
                mute_mic,
                deaf,
                lvl,
            } => {
                if let Some(p) = self.peer.as_mut() {
                    p.mute_mic = mute_mic;
                    p.deaf = deaf;
                    p.level = lvl.min(100);
                    p.status_known = true;
                }
            }
            NetEvent::PeerName(name) => {
                if let Some(peer) = &mut self.peer {
                    peer.name = name;
                    if !peer.avatar_custom {
                        peer.avatar = crate::avatar::display(None, &peer.name);
                    }
                }
            }
            NetEvent::PeerAvatar(avatar) => {
                if let Some(peer) = &mut self.peer {
                    peer.avatar_custom = avatar.is_some();
                    peer.avatar =
                        avatar.unwrap_or_else(|| crate::avatar::display(None, &peer.name));
                }
            }
            NetEvent::PeerSpeaking(v) => {
                if let Some(p) = self.peer.as_mut() {
                    p.speaking = v;
                }
            }
            NetEvent::Text(text) => {
                let name = self
                    .peer
                    .as_ref()
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "собеседник".into());
                self.received_text(name, text);
            }
            NetEvent::TextAck(id) => {
                if let Some((idx, _)) = self.pending.remove(&id) {
                    if let Some(l) = self.chat.get_mut(idx) {
                        l.status = 1;
                        self.chat_layout.get_mut().take();
                    }
                }
            }
            NetEvent::CallEnded(msg) => {
                remember_me::logging::info(
                    "session",
                    format_args!("ended reason={}", remember_me::logging::escape(&msg)),
                );
                self.interrupt_transfers();
                self.overlay = None;
                self.engine.params.set_ptt_active(false);
                self.file_input = None;
                self.selected_link = None;
                self.clear_text_selection();
                self.peer = None;
                self.group_room = None;
                self.group_peers.clear();
                self.chat_selected = None;
                self.incoming = None;
                self.peer_file = None;
                self.input.clear();
                self.focus = Focus::Pane(Pane::Main);
                self.chat_scroll = 0;
                self.status = msg;
                match self.mode {
                    Some(Mode::Host) => self.set_session_screen(Screen::HostWait),
                    Some(Mode::Joiner) => {
                        // сессия доделает сама; экран пусть дождётся
                        self.set_session_screen(Screen::Home);
                    }
                    None => {}
                }
            }
            NetEvent::Fatal(msg) => {
                remember_me::logging::error(
                    "session",
                    format_args!("fatal: {}", remember_me::logging::escape(&msg)),
                );
                self.status = format!("ошибка: {msg}");
                self.stop_session();
                self.mode = None;
                self.set_session_screen(Screen::Home);
            }
        }
    }

    // ── управление сессией ──────────────────────────────────────────────────

    pub fn start_host(&mut self) {
        self.stop_session();
        remember_me::logging::info("app", format_args!("host session start port={}", self.cfg.port));
        self.engine.params.set_loopback(false);
        self.save_all();
        let sess = crate::net::spawn(
            Start::Host {
                cfg: self.cfg.clone(),
            },
            self.engine.clone(),
        );
        self.session = Some(sess);
        self.mode = Some(Mode::Host);
        self.screen = Screen::HostWait;
        self.status = "ожидаю звонок…".into();
    }

    pub fn start_connect(&mut self, target: String) {
        let target = match crate::net::resolve_connect_target(&target, &self.cfg.server_addr) {
            Ok(target) => target,
            Err(error) => {
                remember_me::logging::warn(
                    "app",
                    format_args!("connect target rejected: {}", remember_me::logging::escape(&error)),
                );
                self.set_toast(error);
                return;
            }
        };
        self.stop_session();
        remember_me::logging::info(
            "app",
            format_args!("connect start target={}", remember_me::logging::escape(&target)),
        );
        self.engine.params.set_loopback(false);
        self.conn_cursor = target.len();
        self.conn_input = target.clone();
        self.save_all();
        let sess = crate::net::spawn(
            Start::Joiner {
                cfg: self.cfg.clone(),
                target: target.clone(),
            },
            self.engine.clone(),
        );
        self.session = Some(sess);
        self.mode = Some(Mode::Joiner);
        self.screen = Screen::Call;
        self.status = format!("дозвон до {target}…");
    }

    pub fn stop_session(&mut self) {
        self.interrupt_transfers();
        self.clear_text_selection();
        self.file_input = None;
        if let Some(s) = self.session.as_mut() {
            s.stop();
        }
        self.session = None;
        self.mode = None;
        self.peer = None;
        self.group_room = None;
        self.group_peers.clear();
        self.incoming = None;
        self.peer_file = None;
        self.focus = Focus::Pane(Pane::Main);
        self.overlay = None;
        self.engine.params.set_ptt_active(false);
    }

    // ── настройки: публичные действия ──────────────────────────────────────

    pub fn save_all(&mut self) {
        let p = self.engine.params.clone();
        p.set_gain_in(self.cfg.gain_in);
        p.set_gain_peer(self.cfg.gain_peer);
        p.set_vox_mode(matches!(self.cfg.mic_mode, MicMode::Vox));
        p.set_vad_threshold(self.cfg.vad_threshold);
        p.set_noise_gate(self.cfg.noise_gate);
        p.set_auto_gain(self.cfg.auto_gain);
        p.set_voice_filter(self.cfg.voice_filter);
        p.set_noise_suppression(self.cfg.noise_suppression);
        p.set_noise_aggressiveness(self.cfg.noise_aggressiveness);
        self.cfg.save();
    }

    fn apply_devices(&mut self, input_name: &str, output_name: &str) {
        let _ = input_name;
        let _ = output_name;
        if let Err(e) = self.engine.rebuild_devices(input_name, output_name) {
            // как Discord device update — откат на дефолт
            match self.engine.rebuild_devices("", "") {
                Ok(()) => self.set_toast(format!(
                    "устройство не открылось ({e}); подключено по умолчанию"
                )),
                Err(e2) => self.set_toast(format!("устройства не открылись: {e2}")),
            }
        }
        self.apply_device_names();
    }

    /// Прочитать реальные имена из движка в конфиг.
    fn apply_device_names(&mut self) {
        let (i, o) = self.engine.current_devices();
        self.cfg.input_device = i;
        self.cfg.output_device = o;
        self.cfg.save();
    }

    pub fn set_toast(&mut self, s: String) {
        self.toast = Some((s, Instant::now()));
    }

    /// Смена устройства на лету (в звонке): `I/O` со скроллом списка.
    /// `input` — вход или выход; `back` — против списка.
    fn cycle_device(&mut self, input: bool, back: bool) {
        // свежий список: устройства могли переподключиться
        self.devices = crate::audio::list_devices();
        let (ci, co) = self.engine.current_devices();
        let mut list: Vec<String> = vec![String::new()];
        list.extend(if input {
            self.devices.inputs.clone()
        } else {
            self.devices.outputs.clone()
        });
        let cur = if input { ci.clone() } else { co.clone() };
        let idx = list.iter().position(|n| *n == cur).unwrap_or(0);
        let step: isize = if back { -1 } else { 1 };
        let n_list = list.len() as isize;
        let what = if input { "ввод" } else { "вывод" };
        for k in 1..=n_list {
            let cand = ((idx as isize) + step * k).rem_euclid(n_list) as usize;
            let target = list[cand].clone();
            let (ni, no) = if input {
                (target.clone(), co.clone())
            } else {
                (ci.clone(), target.clone())
            };
            if self.engine.rebuild_devices(&ni, &no).is_ok() {
                let (bi, bo) = self.engine.current_devices();
                let bound = if input { bi.clone() } else { bo.clone() };
                let ok =
                    target.is_empty() == bound.is_empty() && (bound.is_empty() || bound == target);
                if ok {
                    self.cfg.input_device = bi;
                    self.cfg.output_device = bo;
                    self.cfg.save();
                    let shown = if bound.is_empty() {
                        "(по умолчанию)".to_string()
                    } else {
                        bound
                    };
                    self.set_toast(format!("{what}: {shown}"));
                    return;
                }
                // привязалось не то — идём к следующему кандидату
            }
        }
        // перебрали всё — вернуться на дефолт
        let _ = self.engine.rebuild_devices("", "");
        self.set_toast(format!("{what}: ни одно устройство не открылось"));
    }

    // чат-скролл
    pub fn scroll_chat(&mut self, up: bool) {
        let count = self.chat_layout.borrow().as_ref().map_or(0, |c| {
            c.layout
                .rows
                .iter()
                .filter(|r| Some(r.message) == self.chat_selected)
                .count()
        });
        let height = self.chat_view_height.get().max(1);
        if count > height {
            let offset = if up {
                self.chat_scroll.saturating_sub(height)
            } else {
                (self.chat_scroll + height).min(count - height)
            };
            if offset != self.chat_scroll {
                self.chat_scroll = offset;
                return;
            }
        }
        self.move_message(if up { -5 } else { 5 });
    }
    fn move_message(&mut self, delta: isize) {
        self.chat_scroll = 0;
        self.selected_link = None;
        self.clear_text_selection();
        self.focus = Focus::Pane(Pane::Main);
        if self.chat.is_empty() {
            return;
        }
        let current = self.chat_selected.unwrap_or(self.chat.len() - 1);
        self.chat_selected = Some(if self.chat_selected.is_none() {
            current
        } else {
            current
                .saturating_add_signed(delta)
                .min(self.chat.len() - 1)
        });
    }
    pub fn selected_file(&self) -> Option<&TransferUpdate> {
        self.chat_selected
            .and_then(|i| self.chat.get(i))
            .and_then(|l| l.attachment.as_ref())
    }
    fn decide_file(&mut self, accept: bool) {
        let Some(file) = self
            .selected_file()
            .filter(|f| !f.sending && matches!(f.status, TransferStatus::Offered { .. }))
        else {
            return;
        };
        if let Some(session) = &self.session {
            session.send(NetCmd::FileDecision {
                id: file.id,
                peer_id: file.peer_id,
                accept,
            });
        }
    }
    fn activate_message(&mut self) {
        let Some(index) = self.chat_selected else {
            return;
        };
        let Some(line) = self.chat.get(index) else {
            return;
        };
        if let Some(file) = &line.attachment {
            if matches!(file.status, TransferStatus::Offered { .. }) {
                self.decide_file(true);
            } else if file.status == TransferStatus::Complete
                && let Some(path) = &file.path
            {
                self.open_target(OpenTarget::File(path.clone()));
            }
        } else if let Some((start, end)) = crate::chat_links::urls(&line.text).first() {
            self.open_target(OpenTarget::Url(line.text[*start..*end].to_string()));
        }
    }
    fn text_cursor(text: &str, cursor: usize) -> usize {
        let mut cursor = cursor.min(text.len());
        while !text.is_char_boundary(cursor) {
            cursor -= 1;
        }
        cursor
    }
    fn edit_text(text: &mut String, cursor: &mut usize, action: Action) {
        let at = Self::text_cursor(text, *cursor);
        *cursor = match action {
            Action::Left => text[..at].char_indices().next_back().map_or(0, |(i, _)| i),
            Action::Right => text[at..].chars().next().map_or(at, |c| at + c.len_utf8()),
            Action::Home => 0,
            Action::End => text.len(),
            Action::Delete => {
                if let Some(c) = text[at..].chars().next() {
                    text.replace_range(at..at + c.len_utf8(), "");
                }
                at
            }
            _ => at,
        };
    }
    fn insert_text(text: &mut String, cursor: &mut usize, value: &str, max_len: usize) {
        if text.len() + value.len() <= max_len {
            let at = Self::text_cursor(text, *cursor);
            text.insert_str(at, value);
            *cursor = at + value.len();
        }
    }
    fn backspace_text(text: &mut String, cursor: &mut usize) {
        let at = Self::text_cursor(text, *cursor);
        if let Some((previous, _)) = text[..at].char_indices().next_back() {
            text.replace_range(previous..at, "");
            *cursor = previous;
        }
    }
    fn edit_input(&mut self, action: Action) {
        Self::edit_text(&mut self.input, &mut self.input_cursor, action);
    }

    // ── клавиатура ─────────────────────────────────────────────────────────

    pub fn participant_count(&self) -> usize {
        if self.group_room.is_some() {
            self.group_peers.len() + 1
        } else {
            2
        }
    }
    fn push_log(&mut self, message: String) {
        remember_me::logging::info(
            "app",
            format_args!("{}", remember_me::logging::escape(&message)),
        );
        if self.log.len() >= 200 {
            self.log.remove(0);
        }
        self.log.push(message);
    }
    fn remember_room(&mut self, room: &str, server: &str) {
        let target = format!("{}@{}", room.trim(), server.trim());
        if room.len() != 4 || server.trim().is_empty() || target.chars().any(char::is_control) {
            return;
        }
        self.recent_rooms
            .retain(|saved| !saved.eq_ignore_ascii_case(&target));
        self.recent_rooms.insert(0, target);
        self.recent_rooms.truncate(20);
        let saved = self
            .recent_rooms_path
            .as_ref()
            .map(|path| crate::storage::save_recent_rooms(path, &self.recent_rooms));
        if let Some(Err(error)) = saved {
            self.push_log(format!("не удалось сохранить историю комнат: {error}"));
        }
    }
    fn select_recent_room(&mut self, index: usize) {
        let Some(target) = self.recent_rooms.get(index).cloned() else {
            return;
        };
        if self.conn_history.is_none() {
            self.conn_history_draft = Some((self.conn_input.clone(), self.conn_cursor));
        }
        self.conn_history = Some(index);
        self.conn_cursor = target.len();
        self.conn_input = target;
    }
    pub fn session_screen(&self) -> Screen {
        if self.screen == Screen::Settings {
            self.settings_return
        } else {
            self.screen
        }
    }

    fn set_session_screen(&mut self, screen: Screen) {
        if self.screen == Screen::Settings {
            self.settings_return = screen;
        } else {
            self.screen = screen;
        }
    }

    pub fn open_settings(&mut self) {
        if self.screen != Screen::Settings {
            self.settings_return = self.screen;
            self.settings_focus = self.focus;
            self.focus = Focus::Pane(Pane::Main);
            self.screen = Screen::Settings;
            self.engine.params.set_ptt_active(false);
        }
    }

    pub fn on_event(&mut self, ev: Event) {
        if let Event::Paste(text) = ev {
            self.on_action(Action::Paste(text));
            return;
        }
        if let Event::Key(k) = ev {
            if let Some(a) = crate::ui::keymap::action_for(&k, self) {
                self.on_action(a);
            }
        }
    }

    fn home_item(i: usize) -> Action {
        match i {
            0 => Action::Host,
            1 => Action::Connect,
            2 => Action::OpenSettings,
            _ => Action::Quit,
        }
    }

    fn run_home_item(&mut self) {
        self.home_sel = self.home_sel.min(3);
        self.on_action(App::home_item(self.home_sel));
    }

    pub fn on_action(&mut self, a: Action) {
        if a == Action::Ptt(false) {
            self.engine.params.set_ptt_active(false);
            return;
        }
        if a == Action::Quit {
            self.quit = true;
            return;
        }
        if a == Action::ClipboardPaste {
            if self.clipboard_result.is_none() {
                let allow_image = self.screen == Screen::Call && self.overlay.is_none();
                let (tx, rx) = std::sync::mpsc::channel();
                self.clipboard_result = Some(rx);
                let directory = self.cfg.clipboard_directory();
                std::thread::spawn(move || {
                    let _ = tx.send(crate::clipboard::read(allow_image, &directory));
                });
            }
            return;
        }
        if a == Action::CopySelection {
            if self.screen == Screen::Call && self.overlay.is_none() && self.file_input.is_none() {
                self.copy_selection();
            }
            return;
        }
        match a {
            Action::SelectStart(col, row) => {
                if self.screen == Screen::Call
                    && self.overlay.is_none()
                    && self.file_input.is_none()
                {
                    self.on_select_start(col, row);
                }
                return;
            }
            Action::SelectDrag(col, row) => {
                if self.screen == Screen::Call && self.overlay.is_none() {
                    self.on_select_drag(col, row);
                }
                return;
            }
            Action::SelectEnd => {
                self.on_select_end();
                return;
            }
            _ => {}
        }
        if self.overlay == Some(Overlay::Media) {
            match a {
                Action::Ptt(value) => self.engine.params.set_ptt_active(value),
                Action::Cancel => {
                    self.engine.params.set_ptt_active(false);
                    self.overlay = None;
                    self.media = None;
                }
                Action::OpenExternal => {
                    if let Some(media) = &self.media {
                        self.open_external(OpenTarget::File(media.path.clone()));
                    }
                }
                Action::MediaPause | Action::Confirm => {
                    if let Some(media) = &mut self.media {
                        media.paused = !media.paused;
                        if std::env::var("RM_DEBUG").ok().as_deref() == Some("1") {
                            eprintln!("[media] paused={}", media.paused);
                        }
                    }
                }
                Action::Left => {
                    if let Some(media) = &mut self.media {
                        media.step(-1);
                    }
                }
                Action::Right => {
                    if let Some(media) = &mut self.media {
                        media.step(1);
                    }
                }
                Action::Up
                | Action::Down
                | Action::PageUp
                | Action::PageDown
                | Action::Home
                | Action::End => {
                    let delta = match a {
                        Action::Up => -1,
                        Action::Down => 1,
                        Action::PageUp => -20,
                        Action::PageDown => 20,
                        Action::Home => i32::MIN,
                        _ => i32::MAX,
                    };
                    if let Some(media) = &mut self.media {
                        media.scroll_by(delta);
                    }
                }
                Action::Scroll(_, delta) => {
                    if let Some(media) = &mut self.media {
                        media.scroll_by(delta as i32);
                    }
                }
                Action::Quit => self.quit = true,
                _ => {}
            }
            return;
        }
        if self.file_input.is_some() {
            match a {
                Action::Confirm => {
                    let path = self.file_input.take().unwrap();
                    self.file_input_cursor = 0;
                    self.send_file(&path);
                }
                Action::Cancel => {
                    if let Some(path) = &self.file_input {
                        self.clipboard_files
                            .retain(|p| p.to_string_lossy() != path.as_str());
                    }
                    self.file_input = None;
                    self.file_input_cursor = 0;
                }
                Action::Insert(c) => {
                    let mut encoded = [0; 4];
                    let value = c.encode_utf8(&mut encoded);
                    Self::insert_text(
                        self.file_input.as_mut().unwrap(),
                        &mut self.file_input_cursor,
                        value,
                        4096,
                    );
                }
                Action::Backspace => {
                    Self::backspace_text(
                        self.file_input.as_mut().unwrap(),
                        &mut self.file_input_cursor,
                    );
                }
                Action::Paste(text) => {
                    let text = text.trim_end_matches(['\r', '\n']);
                    Self::insert_text(
                        self.file_input.as_mut().unwrap(),
                        &mut self.file_input_cursor,
                        text,
                        4096,
                    );
                }
                a
                @ (Action::Left | Action::Right | Action::Home | Action::End | Action::Delete) => {
                    Self::edit_text(
                        self.file_input.as_mut().unwrap(),
                        &mut self.file_input_cursor,
                        a,
                    );
                }
                _ => {}
            }
            return;
        }
        if let Action::Copy(text) = a {
            self.copy_text(text);
            return;
        }
        if self.overlay == Some(Overlay::Profile) {
            match a {
                Action::EditAvatar if self.call_sel == 0 => {
                    self.overlay = None;
                    self.open_settings();
                    self.settings_sel = ROW_AVATAR;
                    self.settings_toggle();
                    return;
                }
                Action::CycleAvatars => {
                    self.cycle_avatars();
                    return;
                }
                Action::Left => {
                    self.call_sel = self.call_sel.saturating_sub(1);
                    return;
                }
                Action::Right => {
                    self.call_sel =
                        (self.call_sel + 1).min(self.participant_count().saturating_sub(1));
                    return;
                }
                _ => {}
            }
        }
        if let Some(overlay) = self.overlay {
            match a {
                Action::Cancel | Action::Help => self.overlay = None,
                Action::Confirm => {
                    self.overlay = None;
                    if overlay == Overlay::HangUp {
                        self.perform_hangup();
                    }
                }
                _ => {}
            }
            return;
        }
        match a {
            Action::ShowProfile(index) => {
                if index > 0 && self.peer.is_none() && self.group_room.is_none() {
                    self.set_toast("собеседник ещё не подключён".into());
                    return;
                }
                self.call_sel = index.min(self.participant_count().saturating_sub(1));
                self.focus = Focus::Pane(Pane::Side);
                self.engine.params.set_ptt_active(false);
                self.overlay = Some(Overlay::Profile);
                return;
            }
            Action::EditAvatar => {
                self.open_settings();
                self.settings_sel = ROW_AVATAR;
                self.settings_toggle();
                return;
            }
            Action::Update => {
                self.start_update(true);
                return;
            }
            Action::OpenSettings => {
                self.open_settings();
                return;
            }
            Action::Help => {
                self.engine.params.set_ptt_active(false);
                self.overlay = Some(Overlay::Help);
                return;
            }
            _ => {}
        }
        if self.edit.is_some() {
            self.settings_action(a);
            return;
        }
        if self.dev_pick.is_some() {
            self.settings_action(a);
            return;
        }
        match a {
            Action::Insert(c) => self.insert_char(c),
            Action::Backspace => self.backspace_char(),
            a @ (Action::Left | Action::Right | Action::Home | Action::End | Action::Delete)
                if self.screen == Screen::Call && self.focus == Focus::Input =>
            {
                self.edit_input(a)
            }
            Action::Paste(s) => self.paste_text(s),
            _ => match self.screen {
                Screen::Home => self.home_action(a),
                Screen::Connect => self.connect_action(a),
                Screen::HostWait => self.hostwait_action(a),
                Screen::Incoming => self.incoming_action(a),
                Screen::Call => self.call_action(a),
                Screen::Settings => self.settings_action(a),
            },
        }
    }

    fn insert_char(&mut self, c: char) {
        let mut encoded = [0; 4];
        let value = c.encode_utf8(&mut encoded);
        if self.screen == Screen::Connect {
            self.conn_history = None;
            self.conn_history_draft = None;
            Self::insert_text(&mut self.conn_input, &mut self.conn_cursor, value, 4096);
        } else if self.screen == Screen::Call && self.focus == Focus::Input {
            Self::insert_text(
                &mut self.input,
                &mut self.input_cursor,
                value,
                LONG_TEXT_MAX,
            );
        }
    }

    fn backspace_char(&mut self) {
        if self.screen == Screen::Connect {
            self.conn_history = None;
            self.conn_history_draft = None;
            Self::backspace_text(&mut self.conn_input, &mut self.conn_cursor);
        } else if self.screen == Screen::Call && self.focus == Focus::Input {
            Self::backspace_text(&mut self.input, &mut self.input_cursor);
        }
    }

    fn paste_text(&mut self, s: String) {
        if self.screen == Screen::Connect {
            self.conn_history = None;
            self.conn_history_draft = None;
            Self::insert_text(&mut self.conn_input, &mut self.conn_cursor, &s, 4096);
        } else if self.screen == Screen::Call && self.focus == Focus::Input {
            if self.input.len() + s.len() > LONG_TEXT_MAX {
                self.set_toast(format!(
                    "текст больше {} КиБ — уменьшите вставку",
                    LONG_TEXT_MAX / 1024
                ));
            } else {
                Self::insert_text(
                    &mut self.input,
                    &mut self.input_cursor,
                    &s,
                    LONG_TEXT_MAX,
                );
            }
        }
    }

    fn home_action(&mut self, a: Action) {
        match a {
            Action::Up => self.home_sel = self.home_sel.saturating_sub(1),
            Action::Down => self.home_sel = (self.home_sel + 1).min(3),
            Action::Confirm => self.run_home_item(),
            Action::Host => self.start_host(),
            Action::Connect => {
                self.conn_input.clear();
                self.conn_cursor = 0;
                self.conn_history = None;
                self.conn_history_draft = None;
                self.screen = Screen::Connect;
                self.focus = Focus::Input;
            }
            Action::Click(Pane::Side, i) => {
                self.home_sel = i.min(3);
                self.run_home_item();
            }
            Action::Scroll(pane, d) => {
                self.focus = Focus::Pane(pane);
                if pane == Pane::Side {
                    self.home_sel = (self.home_sel as i16 + d.signum()).clamp(0, 3) as usize;
                }
            }
            _ => {}
        }
    }

    fn connect_action(&mut self, a: Action) {
        match a {
            Action::Confirm => {
                let t = self.conn_input.trim().to_string();
                if crate::net::room_code_from_str(&t).is_some() || (t.contains(':') && t.len() > 3)
                {
                    self.start_connect(t);
                } else {
                    self.set_toast("укажите ip:port, КОД@адрес или КОД комнаты".into());
                }
            }
            Action::Up if !self.recent_rooms.is_empty() => {
                let index = self
                    .conn_history
                    .map_or(0, |i| (i + 1).min(self.recent_rooms.len() - 1));
                self.select_recent_room(index);
            }
            Action::Down => match self.conn_history {
                Some(0) => {
                    self.conn_history = None;
                    if let Some((draft, cursor)) = self.conn_history_draft.take() {
                        self.conn_input = draft;
                        self.conn_cursor = cursor;
                    }
                }
                Some(index) => self.select_recent_room(index - 1),
                None => {}
            },
            Action::Click(Pane::Main, index) => self.select_recent_room(index),
            Action::Delete => {
                self.conn_history = None;
                self.conn_history_draft = None;
                Self::edit_text(&mut self.conn_input, &mut self.conn_cursor, Action::Delete);
            }
            a @ (Action::Left | Action::Right | Action::Home | Action::End) => {
                Self::edit_text(&mut self.conn_input, &mut self.conn_cursor, a);
            }
            Action::Cancel => {
                self.screen = Screen::Home;
                self.focus = Focus::Pane(Pane::Side);
            }
            _ => {}
        }
    }

    fn hostwait_action(&mut self, a: Action) {
        match a {
            Action::Up => self.host_sel = self.host_sel.saturating_sub(1),
            Action::Down => {
                let n = self.copy_targets().len();
                if n > 0 {
                    self.host_sel = (self.host_sel + 1).min(n - 1);
                }
            }
            Action::Confirm => {
                let targets = self.copy_targets();
                if let Some((_, text)) =
                    targets.get(self.host_sel.min(targets.len().saturating_sub(1)))
                {
                    self.copy_text(text.clone());
                }
            }
            Action::Cancel => {
                self.stop_session();
                self.screen = Screen::Home;
                self.focus = Focus::Pane(Pane::Side);
                self.status = "меню".into();
            }
            _ => {}
        }
    }

    /// Строки экрана ожидания: (что видно, что копируется).
    pub fn copy_targets(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .hint_addrs
            .iter()
            .map(|a| {
                let ip = a.rsplit_once(' ').map(|(_, t)| t).unwrap_or(a);
                (a.clone(), ip.to_string())
            })
            .collect();
        if let Some(code) = &self.room_code {
            out.push((format!("код комнаты: {code}"), code.clone()));
            let target = format!("{code}@{}", self.cfg.server_addr);
            out.push((target.clone(), target));
        }
        out
    }

    fn copy_text(&mut self, text: String) {
        let preview: String = text.chars().take(48).collect();
        match crate::clipboard::copy(&text) {
            Ok(()) => self.set_toast(format!("скопировано: {preview}")),
            Err(e) => {
                remember_me::logging::warn(
                    "clipboard",
                    format_args!("copy failed: {}", remember_me::logging::escape(&e.to_string())),
                );
                self.set_toast(format!("буфер обмена: {e}"))
            }
        }
    }

    fn copy_current_message(&mut self) {
        let Some(index) = self.chat_selected else {
            self.set_toast("выберите сообщение в чате".into());
            return;
        };
        let Some(line) = self.chat.get(index) else {
            return;
        };
        if line.text.is_empty() {
            self.set_toast("в сообщении нет текста".into());
            return;
        }
        let text = line.text.clone();
        self.copy_text(text);
    }

    fn selected_text(&self) -> Option<String> {
        let selection = self.text_sel.filter(|selection| !selection.is_empty())?;
        let line = self.chat.get(selection.message)?;
        let mut start = selection.range().0.min(line.text.len());
        let mut end = selection.range().1.min(line.text.len());
        while start > 0 && !line.text.is_char_boundary(start) {
            start -= 1;
        }
        while end > 0 && !line.text.is_char_boundary(end) {
            end -= 1;
        }
        (start < end).then(|| line.text[start..end].to_string())
    }

    fn copy_selection(&mut self) {
        if let Some(text) = self.selected_text() {
            self.copy_text(text);
            return;
        }
        self.copy_current_message();
    }

    fn clear_text_selection(&mut self) {
        self.text_sel = None;
        self.select_dragging = false;
    }

    fn boundary_in_row(chat: &[ChatLine], row: &crate::chat_links::Row, col: u16) -> Option<(usize, usize)> {
        if let Some(glyph) = row
            .glyphs
            .iter()
            .find(|glyph| col < glyph.col.saturating_add(glyph.width))
        {
            return Some((row.message, glyph.start));
        }
        if let Some(last) = row.glyphs.last() {
            return Some((row.message, last.end));
        }
        let end = chat.get(row.message).map_or(0, |line| line.text.len());
        Some((row.message, end))
    }

    fn selection_boundary_at(&self, layout: &crate::chat_links::Layout, row: usize, col: u16) -> Option<(usize, usize)> {
        Self::boundary_in_row(&self.chat, layout.rows.get(row)?, col)
    }

    fn selection_point(&self, col: u16, row: u16) -> Option<(usize, usize)> {
        let geo = self.chat_geometry.get();
        if geo.width == 0 || geo.height == 0 {
            return None;
        }
        let cache = self.chat_layout.borrow();
        let layout = &cache.as_ref()?.layout;
        if layout.rows.is_empty() {
            return None;
        }
        let row_idx = if row < geo.y {
            geo.start_row
        } else if row >= geo.y.saturating_add(geo.height) {
            geo.start_row + geo.height.saturating_sub(1) as usize
        } else {
            geo.start_row + (row - geo.y) as usize
        };
        let row_idx = row_idx.min(layout.rows.len() - 1);
        let content_col = col
            .saturating_sub(geo.x.saturating_add(2))
            .min(geo.content_width);
        self.selection_boundary_at(layout, row_idx, content_col)
    }

    fn begin_or_update_selection(&mut self, col: u16, row: u16, drag: bool) {
        let Some((message, byte_col)) = self.selection_point(col, row) else {
            return;
        };
        if !drag {
            self.focus = Focus::Pane(Pane::Main);
            self.selected_link = None;
            self.chat_selected = Some(message);
            self.text_sel = Some(TextSelection {
                message,
                anchor: byte_col,
                focus: byte_col,
            });
            self.select_dragging = true;
            return;
        }
        if !self.select_dragging {
            return;
        }
        let Some(mut selection) = self.text_sel else {
            return;
        };
        let focus = if message == selection.message {
            byte_col
        } else if message < selection.message {
            0
        } else {
            self.chat
                .get(selection.message)
                .map_or(0, |line| line.text.len())
        };
        selection.focus = focus.min(
            self.chat
                .get(selection.message)
                .map_or(focus, |line| line.text.len()),
        );
        self.text_sel = Some(selection);
    }

    fn move_selection(&mut self, action: Action) {
        let Some(mut selection) = self.text_sel else {
            return;
        };
        let Some(line) = self.chat.get(selection.message) else {
            self.text_sel = None;
            return;
        };
        let len = line.text.len();
        let mut focus = selection.focus.min(len);
        while focus > 0 && !line.text.is_char_boundary(focus) {
            focus -= 1;
        }
        match action {
            Action::Left => {
                if focus > 0 {
                    focus = line.text[..focus]
                        .char_indices()
                        .next_back()
                        .map_or(0, |(i, _)| i);
                }
            }
            Action::Right => {
                if focus < len {
                    focus += line.text[focus..]
                        .chars()
                        .next()
                        .map_or(0, |c| c.len_utf8());
                }
            }
            Action::Home | Action::End | Action::Up | Action::Down | Action::PageUp
            | Action::PageDown => {
                let cache = self.chat_layout.borrow();
                let rows = cache.as_ref().map(|cache| cache.layout.rows.as_slice());
                let message_rows: Vec<&crate::chat_links::Row> = rows
                    .map(|rows| {
                        rows.iter()
                            .filter(|row| row.message == selection.message)
                            .collect()
                    })
                    .unwrap_or_default();
                let current_row = message_rows
                    .iter()
                    .position(|row| {
                        row.glyphs
                            .iter()
                            .any(|glyph| focus >= glyph.start && focus <= glyph.end)
                    })
                    .unwrap_or_else(|| {
                        message_rows
                            .iter()
                            .rposition(|row| {
                                row.glyphs.last().is_some_and(|glyph| glyph.start <= focus)
                            })
                            .unwrap_or(0)
                    });
                match action {
                    Action::Home | Action::End => {
                        if let Some(row) = message_rows.get(current_row) {
                            let first = row.glyphs.first().map(|g| g.start);
                            let last = row.glyphs.last().map(|g| g.end);
                            if let (Some(first), Some(last)) = (first, last) {
                                focus = if action == Action::Home { first } else { last };
                            } else {
                                focus = if action == Action::Home { 0 } else { len };
                            }
                        } else {
                            focus = if action == Action::Home { 0 } else { len };
                        }
                    }
                    _ => {
                        if !message_rows.is_empty() {
                            let current_col = message_rows
                                .get(current_row)
                                .and_then(|row| {
                                    row.glyphs
                                        .iter()
                                        .find(|glyph| focus >= glyph.start && focus <= glyph.end)
                                        .map(|glyph| glyph.col)
                                })
                                .unwrap_or(0);
                            let step = match action {
                                Action::Up => -1isize,
                                Action::Down => 1,
                                Action::PageUp => {
                                    -(self.chat_view_height.get().max(1) as isize)
                                }
                                Action::PageDown => self.chat_view_height.get().max(1) as isize,
                                _ => 0,
                            };
                            let target = current_row
                                .saturating_add_signed(step)
                                .min(message_rows.len() - 1);
                            if let Some(row) = message_rows.get(target)
                                && let Some((_, byte)) =
                                    Self::boundary_in_row(&self.chat, row, current_col)
                            {
                                focus = byte.min(len);
                            }
                        }
                    }
                }
            }
            _ => return,
        }
        selection.focus = focus;
        self.text_sel = Some(selection);
    }

    fn on_select_start(&mut self, col: u16, row: u16) {
        self.begin_or_update_selection(col, row, false);
    }
    fn on_select_drag(&mut self, col: u16, row: u16) {
        self.begin_or_update_selection(col, row, true);
    }
    fn on_select_end(&mut self) {
        self.select_dragging = false;
        if self.text_sel.is_some_and(|selection| selection.is_empty()) {
            self.text_sel = None;
        } else if let Some(selection) = self.text_sel {
            remember_me::logging::debug(
                "ui",
                format_args!(
                    "selection message={} bytes={}..{}",
                    selection.message,
                    selection.range().0,
                    selection.range().1
                ),
            );
        }
    }

    fn toggle_text_selection(&mut self) {
        if self.text_sel.is_some() {
            self.clear_text_selection();
            return;
        }
        let Some(index) = self.chat_selected.or_else(|| self.chat.len().checked_sub(1)) else {
            return;
        };
        let Some(line) = self.chat.get(index) else {
            return;
        };
        if line.text.is_empty() {
            self.set_toast("в сообщении нет текста для выделения".into());
            return;
        }
        self.focus = Focus::Pane(Pane::Main);
        self.selected_link = None;
        self.chat_selected = Some(index);
        self.text_sel = Some(TextSelection {
            message: index,
            anchor: 0,
            focus: line.text.len(),
        });
    }

    fn incoming_action(&mut self, a: Action) {
        match a {
            Action::Accept => {
                if let Some(s) = self.session.as_mut() {
                    s.send(NetCmd::AcceptCall);
                }
                self.screen = Screen::Call;
                self.status = "принимаю…".into();
            }
            Action::Decline => {
                if let Some(s) = self.session.as_mut() {
                    s.send(NetCmd::DeclineCall);
                }
                self.screen = Screen::HostWait;
                self.status = "звонок отклонён".into();
            }
            _ => {}
        }
    }

    fn call_action(&mut self, a: Action) {
        if self.focus == Focus::Pane(Pane::Main) && self.text_sel.is_some() {
            match a {
                Action::Left
                | Action::Right
                | Action::Up
                | Action::Down
                | Action::Home
                | Action::End
                | Action::PageUp
                | Action::PageDown => {
                    self.move_selection(a);
                    return;
                }
                Action::Cancel => {
                    self.clear_text_selection();
                    return;
                }
                Action::TextSelect => {
                    self.toggle_text_selection();
                    return;
                }
                Action::CopyMessage | Action::CopySelection => {
                    self.copy_selection();
                    return;
                }
                _ => {}
            }
        }
        match a {
            Action::CopyMessage => self.copy_current_message(),
            Action::CopySelection => self.copy_selection(),
            Action::TextSelect => self.toggle_text_selection(),
            Action::ToggleMute => {
                let v = !self.engine.params.mute_mic();
                self.engine.params.set_mute_mic(v);
                self.cfg_save_state();
            }
            Action::ToggleDeaf => {
                let v = !self.engine.params.deaf();
                self.engine.params.set_deaf(v);
                self.cfg_save_state();
            }
            Action::ToggleAutoGain => {
                let v = !self.engine.params.auto_gain();
                self.engine.params.set_auto_gain(v);
                self.cfg_save_state();
            }
            Action::ToggleEcho => self.toggle_echo(),
            Action::GainPeer(d) => {
                let v = (self.engine.params.gain_peer() as i16 + d).clamp(0, 200) as u8;
                self.engine.params.set_gain_peer(v);
                self.cfg_save_state();
            }
            Action::GainMic(d) => {
                let v = (self.engine.params.gain_in() as i16 + d).clamp(0, 200) as u8;
                self.engine.params.set_gain_in(v);
                self.cfg_save_state();
            }
            Action::DeviceCycle { input } => self.cycle_device(input, false),
            Action::SendFile => {
                self.engine.params.set_ptt_active(false);
                self.file_input = Some(String::new());
                self.file_input_cursor = 0;
                self.selected_link = None;
            }
            Action::CancelFile => {
                if let Some(file) = self.selected_file().filter(|f| f.active()).or_else(|| {
                    self.chat
                        .iter()
                        .rev()
                        .filter_map(|l| l.attachment.as_ref())
                        .find(|f| f.active())
                }) && let Some(session) = &self.session
                {
                    session.send(NetCmd::CancelFile(file.id));
                }
            }
            Action::FileDecision(accept) => self.decide_file(accept),
            Action::OpenLink(index) => self.open_link(index),
            Action::NextLink(reverse) => {
                self.chat_selected = None;
                let count = self.chat_targets.borrow().len();
                if count > 0 {
                    self.focus = Focus::Pane(Pane::Main);
                    self.selected_link = Some(match self.selected_link {
                        Some(i) => {
                            if reverse {
                                (i + count - 1) % count
                            } else {
                                (i + 1) % count
                            }
                        }
                        None => self
                            .chat_hits
                            .borrow()
                            .iter()
                            .min_by_key(|h| (h.area.y, h.area.x))
                            .map_or(0, |h| h.index),
                    });
                }
            }
            Action::HangUp => {
                self.engine.params.set_ptt_active(false);
                self.overlay = Some(Overlay::HangUp);
            }
            Action::Confirm => {
                if self.focus == Focus::Input {
                    self.send_chat();
                    self.focus = Focus::Pane(Pane::Main);
                } else if let Some(index) = self.selected_link {
                    self.open_link(index);
                } else {
                    self.activate_message();
                }
            }
            Action::Cancel => {
                if self.focus == Focus::Input {
                    self.focus = Focus::Pane(Pane::Main);
                }
            }
            Action::FocusInput => {
                self.engine.params.set_ptt_active(false);
                if self.focus != Focus::Input {
                    self.input_cursor = self.input.len();
                }
                self.focus = Focus::Input;
                self.selected_link = None;
                self.chat_selected = None;
                self.chat_scroll = 0;
                self.clear_text_selection();
            }
            Action::NextPane => {
                self.selected_link = None;
                self.clear_text_selection();
                self.engine.params.set_ptt_active(false);
                self.focus = match self.focus {
                    Focus::Pane(Pane::Side) => Focus::Pane(Pane::Main),
                    _ => Focus::Pane(Pane::Side),
                };
            }
            Action::Up => {
                if self.focus == Focus::Pane(Pane::Side) {
                    self.call_sel = self.call_sel.saturating_sub(1);
                } else {
                    self.move_message(-1);
                }
            }
            Action::Down => {
                if self.focus == Focus::Pane(Pane::Side) {
                    self.call_sel =
                        (self.call_sel + 1).min(self.participant_count().saturating_sub(1));
                } else {
                    self.move_message(1);
                }
            }
            Action::Home => {
                self.focus = Focus::Pane(Pane::Main);
                self.chat_scroll = 0;
                self.clear_text_selection();
                if !self.chat.is_empty() {
                    self.chat_selected = Some(0);
                    self.selected_link = None;
                }
            }
            Action::End => {
                self.focus = Focus::Pane(Pane::Main);
                self.chat_selected = self.chat.len().checked_sub(1);
                self.chat_scroll = 0;
                self.selected_link = None;
                self.clear_text_selection();
            }
            Action::PageUp => self.scroll_chat(true),
            Action::PageDown => self.scroll_chat(false),
            Action::Click(Pane::Side, i) => {
                self.call_sel = i.min(self.participant_count().saturating_sub(1));
                self.focus = Focus::Pane(Pane::Side);
                self.clear_text_selection();
            }
            Action::Click(Pane::Main, index) => {
                self.chat_scroll = 0;
                self.focus = Focus::Pane(Pane::Main);
                self.selected_link = None;
                self.clear_text_selection();
                self.chat_selected =
                    (!self.chat.is_empty()).then_some(index.min(self.chat.len().saturating_sub(1)));
            }
            Action::Scroll(pane, d) => {
                self.focus = Focus::Pane(pane);
                match pane {
                    Pane::Main => self.move_message(d as isize),
                    Pane::Side => {
                        self.call_sel = (self.call_sel as i16 + d.signum())
                            .clamp(0, self.participant_count().saturating_sub(1) as i16)
                            as usize;
                    }
                }
            }
            Action::Ptt(v) => self.engine.params.set_ptt_active(v),
            _ => {}
        }
    }

    fn perform_hangup(&mut self) {
        self.engine.params.set_ptt_active(false);
        if let Some(s) = self.session.as_mut() {
            s.send(NetCmd::HangUp {
                reason: REASON_HANGUP,
            });
        }
        self.status = "завершаю звонок…".into();
    }

    fn settings_move(&mut self, delta: isize) {
        let rows: Vec<usize> = SETTINGS_SECTIONS
            .iter()
            .flat_map(|(_, rows)| rows.iter().copied())
            .collect();
        let current = rows
            .iter()
            .position(|row| *row == self.settings_sel)
            .unwrap_or(0);
        self.settings_sel = rows[current.saturating_add_signed(delta).min(rows.len() - 1)];
    }

    fn settings_action(&mut self, a: Action) {
        if self.edit.is_some() {
            match a {
                Action::Backspace => {
                    if let Some((_, buf)) = self.edit.as_mut() {
                        Self::backspace_text(buf, &mut self.edit_cursor);
                    }
                }
                Action::Insert(c) => {
                    let mut encoded = [0; 4];
                    let value = c.encode_utf8(&mut encoded);
                    if let Some((row, buf)) = self.edit.as_mut() {
                        let max_len = if matches!(*row, ROW_DOWNLOAD | ROW_AVATAR | ROW_CLIPBOARD) {
                            4096
                        } else {
                            64
                        };
                        Self::insert_text(buf, &mut self.edit_cursor, value, max_len);
                    }
                }
                Action::Paste(s) => {
                    if let Some((row, buf)) = self.edit.as_mut() {
                        let max_len = if matches!(*row, ROW_DOWNLOAD | ROW_AVATAR | ROW_CLIPBOARD) {
                            4096
                        } else {
                            64
                        };
                        Self::insert_text(buf, &mut self.edit_cursor, &s, max_len);
                    }
                }
                a
                @ (Action::Left | Action::Right | Action::Home | Action::End | Action::Delete) => {
                    if let Some((_, buf)) = self.edit.as_mut() {
                        Self::edit_text(buf, &mut self.edit_cursor, a);
                    }
                }
                Action::Confirm => self.commit_edit(),
                _ => {}
            }
            return;
        }
        if self.dev_pick.is_some() {
            match a {
                Action::Up => {
                    if let Some(pick) = self.dev_pick.as_mut() {
                        pick.idx = pick.idx.saturating_sub(1);
                    }
                }
                Action::Down => {
                    let len = if self.dev_pick.as_ref().unwrap().input {
                        self.devices.inputs.len()
                    } else {
                        self.devices.outputs.len()
                    };
                    if let Some(pick) = self.dev_pick.as_mut() {
                        pick.idx = (pick.idx + 1).min(len);
                    }
                }
                Action::Confirm => self.commit_dev_pick(),
                Action::Click(Pane::Side, index) => {
                    if let Some(pick) = self.dev_pick.as_mut() {
                        pick.idx = index;
                    }
                    self.commit_dev_pick();
                }
                Action::Cancel => self.dev_pick = None,
                _ => {}
            }
            return;
        }
        match a {
            Action::Up => self.settings_move(-1),
            Action::Click(Pane::Side, index) => {
                self.settings_sel = index.min(SETTINGS_ROWS - 1);
                self.settings_toggle();
            }
            Action::Scroll(_, delta) => self.settings_move(delta as isize),
            Action::Down => self.settings_move(1),
            Action::Left => self.settings_adjust(-5),
            Action::Right => self.settings_adjust(5),
            Action::Confirm => self.settings_toggle(),
            Action::Cancel => {
                self.screen = self.settings_return;
                self.focus = self.settings_focus;
            }
            Action::ToggleEcho => self.toggle_echo(),
            _ => {}
        }
    }

    fn commit_edit(&mut self) {
        let Some((row, buf)) = self.edit.take() else {
            return;
        };
        let buf = buf.trim().to_string();
        match row {
            ROW_NAME => {
                let name = crate::profile::normalize_name(&buf);
                if !name.is_empty() {
                    self.cfg.name = name;
                    if let Some(session) = &self.session {
                        session.send(NetCmd::Name(self.cfg.name.clone()));
                    }
                    self.avatar = crate::avatar::display(self.cfg.avatar.as_ref(), &self.cfg.name);
                }
            }
            ROW_PORT => {
                if let Ok(p) = buf.parse::<u16>()
                    && p > 0
                {
                    self.cfg.port = p;
                }
            }
            ROW_AVATAR => {
                self.load_avatar(&buf);
                return;
            }
            ROW_SERVER => self.cfg.server_addr = buf,
            ROW_CLIPBOARD => self.cfg.clipboard_dir = buf,
            ROW_DOWNLOAD => {
                self.cfg.download_dir = buf;
                if let Some(session) = &self.session {
                    session.send(NetCmd::DownloadDirectory(self.cfg.download_directory()));
                }
            }
            _ => {}
        }
        self.save_all();
    }

    fn commit_dev_pick(&mut self) {
        let Some(pick) = self.dev_pick.take() else {
            return;
        };
        let dev = if pick.idx == 0 {
            String::new()
        } else if pick.input {
            self.devices.inputs[pick.idx - 1].clone()
        } else {
            self.devices.outputs[pick.idx - 1].clone()
        };
        let (ci, co) = self.engine.current_devices();
        if pick.input {
            self.apply_devices(&dev, &co);
        } else {
            self.apply_devices(&ci, &dev);
        }
        self.devices = crate::audio::list_devices();
    }

    fn settings_adjust(&mut self, d: i16) {
        if matches!(self.settings_sel, ROW_AVATAR_ROUND | ROW_MEDIA_VIEW) {
            self.settings_toggle();
            return;
        }
        if self.settings_sel == ROW_AVATAR_RESOLUTION {
            self.adjust_avatar_resolution(d.signum());
            return;
        }
        let p = self.engine.params.clone();
        match self.settings_sel {
            ROW_GAIN_IN => p.set_gain_in((p.gain_in() as i16 + d).clamp(0, 200) as u8),
            ROW_GAIN_PEER => p.set_gain_peer((p.gain_peer() as i16 + d).clamp(0, 200) as u8),
            ROW_VAD => p.set_vad_threshold((p.vad_threshold() as i16 + d).clamp(0, 100) as u8),
            ROW_DENOISE => {
                let level = (p.noise_aggressiveness() as i16 + d.signum()).clamp(1, 3) as u8;
                p.set_noise_aggressiveness(level);
            }
            _ => return,
        }
        self.cfg_save_state();
    }

    fn settings_toggle(&mut self) {
        match self.settings_sel {
            ROW_NAME | ROW_PORT | ROW_SERVER | ROW_DOWNLOAD | ROW_AVATAR | ROW_CLIPBOARD => {
                let val = match self.settings_sel {
                    ROW_NAME => self.cfg.name.clone(),
                    ROW_PORT => self.cfg.port.to_string(),
                    ROW_DOWNLOAD => self.cfg.download_directory().display().to_string(),
                    ROW_AVATAR => self.cfg.avatar_file.clone(),
                    ROW_CLIPBOARD => self.cfg.clipboard_dir.clone(),
                    _ => self.cfg.server_addr.clone(),
                };
                self.edit_cursor = val.len();
                self.edit = Some((self.settings_sel, val));
            }
            ROW_GAIN_IN | ROW_GAIN_PEER | ROW_VAD => {}
            ROW_MIC_MODE => {
                let vox = !self.engine.params.vox_mode();
                self.engine.params.set_vox_mode(vox);
                self.cfg.mic_mode = if vox { MicMode::Vox } else { MicMode::Ptt };
                self.cfg_save_state();
            }
            ROW_GATE => {
                self.engine.params.set_noise_gate(!self.noise_gate_on());
                self.cfg_save_state();
            }
            ROW_IN_DEV => {
                self.dev_pick = Some(DevPick {
                    input: true,
                    idx: 0,
                })
            }
            ROW_OUT_DEV => {
                self.dev_pick = Some(DevPick {
                    input: false,
                    idx: 0,
                })
            }
            ROW_ECHO => self.toggle_echo(),
            ROW_FILTER => {
                self.engine
                    .params
                    .set_voice_filter(!self.engine.params.voice_filter());
                self.cfg_save_state();
            }
            ROW_DENOISE => {
                self.engine
                    .params
                    .set_noise_suppression(!self.engine.params.noise_suppression());
                self.cfg_save_state();
            }
            ROW_AVATAR_STYLE => self.cycle_avatars(),
            ROW_AVATAR_ROUND => {
                self.cfg.avatar_round = !self.cfg.avatar_round;
                self.cfg.save();
            }
            ROW_MEDIA_VIEW => {
                self.cfg.media_in_terminal = !self.cfg.media_in_terminal;
                self.cfg.save();
            }
            ROW_AVATAR_RESOLUTION => self.adjust_avatar_resolution(1),
            ROW_AVATAR_CLEAR => {
                self.load_avatar("");
            }
            ROW_AUTO_UPDATE => {
                self.cfg.auto_update = !self.cfg.auto_update;
                self.cfg.save();
            }
            ROW_AUTO_GAIN => {
                self.engine
                    .params
                    .set_auto_gain(!self.engine.params.auto_gain());
                self.cfg_save_state();
            }
            _ => {}
        }
    }

    fn cycle_avatars(&mut self) {
        self.cfg.avatar_style = if self.cfg.avatar_style == crate::avatar::AvatarStyle::Pixel {
            crate::avatar::AvatarStyle::Ascii
        } else {
            crate::avatar::AvatarStyle::Pixel
        };
        self.cfg.save();
    }
    fn load_avatar(&mut self, path: &str) {
        if path.trim().is_empty() {
            self.cfg.avatar = None;
            self.cfg.avatar_original = None;
            self.cfg.avatar_file.clear();
            self.avatar_load = None;
            self.apply_avatar();
            return;
        }
        if self.avatar_load.is_some() {
            self.set_toast("аватарка ещё обрабатывается".into());
            return;
        }
        self.engine.params.set_ptt_active(false);
        let path = crate::config::expand_path(path);
        let source = path.display().to_string();
        let resolution = self.cfg.avatar_resolution;
        let smooth = self.cfg.avatar_smooth;
        let (tx, rx) = std::sync::mpsc::channel();
        self.avatar_load = Some(rx);
        std::thread::spawn(move || {
            let result = crate::avatar::Avatar::load_original(&path).map(|original| {
                (
                    if smooth {
                        original.clone()
                    } else {
                        original.resized(resolution)
                    },
                    original,
                    source,
                )
            });
            let _ = tx.send(result);
        });
        self.set_toast("готовим аватарку… голос продолжает работать".into());
    }
    fn adjust_avatar_resolution(&mut self, direction: i16) {
        if self.avatar_load.is_some() {
            self.set_toast("аватарка ещё обрабатывается".into());
            return;
        }
        let sizes = crate::avatar::RESOLUTIONS;
        let index = if self.cfg.avatar_smooth {
            sizes.len()
        } else {
            sizes
                .iter()
                .position(|&n| n == self.cfg.avatar_resolution)
                .unwrap_or(4)
        };
        let index = (index as i16 + direction).rem_euclid(sizes.len() as i16 + 1) as usize;
        let smooth = index == sizes.len();
        let resolution = if smooth { 256 } else { sizes[index] };
        if self.cfg.avatar.is_none() {
            self.cfg.avatar_resolution = resolution;
            self.cfg.avatar_smooth = smooth;
            self.cfg.save();
            return;
        }
        let cached = self
            .cfg
            .avatar_original
            .as_ref()
            .filter(|a| a.valid() && a.side() >= resolution as usize)
            .cloned();
        let source = self.cfg.avatar_file.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.avatar_load = Some(rx);
        std::thread::spawn(move || {
            let original = cached.map(Ok).unwrap_or_else(|| {
                crate::avatar::Avatar::load_original(&crate::config::expand_path(&source)).map_err(
                    |_| {
                        "для старой аватарки выберите картинку заново: исходный файл не найден"
                            .to_string()
                    },
                )
            });
            let _ = tx.send(original.map(|original| {
                (
                    if smooth {
                        crate::avatar::Avatar::full_color(original.rgba())
                    } else {
                        original.resized(resolution)
                    },
                    original,
                    source,
                )
            }));
        });
        self.set_toast(format!("готовим аватарку {resolution}×{resolution}…"));
    }
    fn apply_avatar(&mut self) {
        self.avatar = crate::avatar::display(self.cfg.avatar.as_ref(), &self.cfg.name);
        if let Some(session) = &self.session {
            session.send(NetCmd::Avatar(self.cfg.avatar.clone().map(Arc::new)));
        }
        self.cfg.save();
    }
    pub fn toggle_echo(&mut self) {
        if self.session.is_some() {
            self.set_toast("Эхо-тест доступен после завершения сессии".into());
            return;
        }
        let v = !self.engine.params.loopback();
        self.engine.params.set_loopback(v);
        self.set_toast(if v {
            "эхо-тест ВКЛ (слышите себя)".into()
        } else {
            "эхо-тест выключен".into()
        });
    }

    pub fn noise_gate_on(&self) -> bool {
        self.engine.params.noise_gate()
    }

    // сохранение текущего состояния движка в конфиг (вызываем при каждой правке)
    fn cfg_save_state(&mut self) {
        let p = self.engine.params.clone();
        self.cfg.gain_in = p.gain_in();
        self.cfg.gain_peer = p.gain_peer();
        self.cfg.vad_threshold = p.vad_threshold();
        self.cfg.mic_mode = if p.vox_mode() {
            MicMode::Vox
        } else {
            MicMode::Ptt
        };
        self.cfg.noise_gate = self.noise_gate_on();
        self.cfg.auto_gain = p.auto_gain();
        self.cfg.voice_filter = p.voice_filter();
        self.cfg.noise_suppression = p.noise_suppression();
        self.cfg.noise_aggressiveness = p.noise_aggressiveness();
        self.cfg.save();
    }

    // статус-тост со временем
    pub fn tick_toast(&mut self) {
        if let Some((_, t)) = self.toast {
            if t.elapsed() > Duration::from_secs(4) {
                self.toast = None;
            }
        }
    }
}

// ── чат-лог ────────────────────────────────────────────────────────────────

fn fmt_ts() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as libc::time_t;
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        #[cfg(unix)]
        libc::localtime_r(&secs, &mut tm);
        #[cfg(windows)]
        libc::localtime_s(&mut tm, &secs);
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

/// Ключ чата собеседника: безопасное имя файла, максимум 24 символа.
fn chat_peer_key(name: &str) -> String {
    let s: String = name
        .trim()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(24)
        .collect();
    if s.is_empty() { "peer".to_string() } else { s }
}

fn chat_path(key: &str) -> std::path::PathBuf {
    let directory = crate::storage::logs_directory();
    let _ = crate::storage::private_directory(&directory);
    directory.join(format!("chat-{key}.log"))
}

// A versioned tab-separated record keeps ownership separate from the actual
// nickname. Escape controls so messages and names cannot create extra records.
fn escape_log(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn unescape_log(value: &str) -> String {
    let mut chars = value.chars();
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(c) => {
                    out.push(c);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn chat_record(mine: bool, name: &str, text: &str) -> String {
    format!(
        "@rm2\t{}\t{}\t{}",
        u8::from(mine),
        escape_log(name),
        escape_log(text)
    )
}

fn append_chat_log(key: &str, mine: bool, name: &str, text: &str) {
    if let Ok(mut f) = crate::storage::log_options().open(chat_path(key)) {
        let _ = writeln!(f, "[{}] {}", fmt_ts(), chat_record(mine, name, text));
    }
}

fn append_file_log(key: &str, line: &ChatLine) {
    if let Ok(record) = toml::to_string(line)
        && let Ok(mut file) = crate::storage::log_options().open(chat_path(key))
    {
        let _ = writeln!(file, "[{}] @rm3\t{}", fmt_ts(), escape_log(&record));
    }
}

fn parse_chat_log(body: &str, my_name: &str) -> Vec<ChatLine> {
    body.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let rest = line.split_once("] ").map(|(_, r)| r).unwrap_or(line);
            if let Some(record) = rest.strip_prefix("@rm3\t")
                && let Ok(mut line) = toml::from_str::<ChatLine>(&unescape_log(record))
            {
                line.status = 3;
                return line;
            }
            if let Some(fields) = rest.strip_prefix("@rm2\t") {
                let mut fields = fields.splitn(3, '\t');
                let mine = fields.next() == Some("1");
                let name = unescape_log(fields.next().unwrap_or(""));
                let text = unescape_log(fields.next().unwrap_or(""));
                ChatLine {
                    mine,
                    name,
                    text,
                    status: 3,
                    attachment: None,
                }
            } else {
                // Legacy logs stored only "Я" for own messages. The historical
                // nickname is unrecoverable; display the current local nickname.
                let (who, text) = rest.split_once(": ").unwrap_or(("собеседник", rest));
                let mine = who == "Я";
                ChatLine {
                    mine,
                    name: if mine {
                        my_name.to_string()
                    } else {
                        who.to_string()
                    },
                    text: text.to_string(),
                    status: 3,
                    attachment: None,
                }
            }
        })
        .collect()
}

fn load_chat_log(key: &str, my_name: &str) -> Vec<ChatLine> {
    std::fs::read_to_string(chat_path(key))
        .map(|body| parse_chat_log(&body, my_name))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attachment_preview_and_clipboard_prompt_preserve_the_call_and_chat_draft() {
        let path = std::env::temp_dir().join(format!("rm-preview-{}.png", std::process::id()));
        image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]))
            .save(&path)
            .unwrap();
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.input = "черновик".into();
        app.engine.params.set_ptt_active(true);
        app.open_target(OpenTarget::File(path.clone()));
        assert_eq!(app.overlay, Some(Overlay::Media));
        app.on_action(Action::Cancel);
        assert!(app.media.is_none());
        assert_eq!(app.screen, Screen::Call);
        assert_eq!(app.input, "черновик");
        let (tx, rx) = std::sync::mpsc::channel();
        app.clipboard_result = Some(rx);
        let temporary = tempfile::Builder::new()
            .suffix(".png")
            .tempfile()
            .unwrap()
            .into_temp_path();
        std::fs::copy(&path, &temporary).unwrap();
        let pasted = temporary.to_path_buf();
        tx.send(Ok(crate::clipboard::Input::Image(temporary)))
            .unwrap();
        app.poll();
        assert_eq!(app.file_input.as_deref(), pasted.to_str());
        assert!(
            app.chat.is_empty(),
            "pasting must wait for Enter before offering a file"
        );
        app.on_action(Action::Cancel);
        assert!(app.file_input.is_none());
        assert!(!pasted.exists());
        assert_eq!(app.input, "черновик");
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn maximum_avatar_quality_rounding_and_viewer_preferences_are_live_settings() {
        let original =
            crate::avatar::Avatar::full_color(image::RgbaImage::from_fn(256, 256, |x, y| {
                image::Rgba([x as u8, y as u8, 80, 255])
            }));
        let mut app = App::for_test(Config {
            avatar: Some(original.resized(256)),
            avatar_original: Some(original),
            avatar_resolution: 256,
            ..Default::default()
        });
        app.settings_sel = ROW_AVATAR_RESOLUTION;
        app.settings_adjust(5);
        let end = Instant::now() + Duration::from_secs(5);
        while app.avatar_load.is_some() && Instant::now() < end {
            app.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.cfg.avatar_smooth && app.avatar.is_full());
        app.settings_sel = ROW_AVATAR_ROUND;
        app.settings_toggle();
        assert!(app.cfg.avatar_round);
        app.settings_sel = ROW_MEDIA_VIEW;
        app.settings_toggle();
        assert!(!app.cfg.media_in_terminal);
        app.settings_sel = ROW_AVATAR_RESOLUTION;
        app.settings_adjust(5);
        let end = Instant::now() + Duration::from_secs(5);
        while app.avatar_load.is_some() && Instant::now() < end {
            app.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.cfg.avatar_smooth);
        assert_eq!(app.avatar.side(), 8);
    }

    #[test]
    fn live_peer_name_updates_authors_and_identicons_without_replacing_a_photo() {
        let mut app = App::for_test(Config::default());
        app.handle_net(NetEvent::InCall {
            peer_name: "Старое".into(),
            peer_addr: "127.0.0.1:1".into(),
        });
        app.handle_net(NetEvent::PeerName("Новое".into()));
        let peer = app.peer.as_ref().unwrap();
        assert_eq!(peer.name, "Новое");
        assert_eq!(*peer.avatar, crate::avatar::Avatar::identicon("Новое"));
        let photo = crate::avatar::display(None, "a custom image");
        app.handle_net(NetEvent::PeerAvatar(Some(photo.clone())));
        app.handle_net(NetEvent::PeerName("Третье".into()));
        assert!(Arc::ptr_eq(&app.peer.as_ref().unwrap().avatar, &photo));
        app.handle_net(NetEvent::Text("После переименования".into()));
        assert_eq!(app.chat.last().unwrap().name, "Третье");
        app.handle_net(NetEvent::PeerAvatar(None));
        assert_eq!(
            *app.peer.as_ref().unwrap().avatar,
            crate::avatar::Avatar::identicon("Третье")
        );
    }

    #[test]
    fn attachments_keep_real_names_and_local_paths_in_history() {
        let line = ChatLine {
            mine: false,
            name: "Друг".into(),
            text: "файл".into(),
            status: 3,
            attachment: Some(TransferUpdate {
                id: 17,
                peer_id: None,
                peer_name: None,
                sending: false,
                name: "имя файла.txt".into(),
                size: 5,
                done: 5,
                status: TransferStatus::Complete,
                path: Some(std::path::PathBuf::from("/tmp/downloads/имя файла.txt")),
            }),
        };
        let body = format!(
            "[12:00] @rm3\t{}\n",
            escape_log(&toml::to_string(&line).unwrap())
        );
        let restored = parse_chat_log(&body, "ЯСейчас");
        assert_eq!(restored[0].name, "Друг");
        let file = restored[0].attachment.as_ref().unwrap();
        assert_eq!(file.status, TransferStatus::Complete);
        assert_eq!(file.path, line.attachment.unwrap().path);
        assert_eq!(restored[0].status, 3);
    }

    #[test]
    fn file_prompt_preserves_chat_draft_and_bracketed_paste() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.focus = Focus::Input;
        app.input = "черновик".into();
        key(
            &mut app,
            KeyCode::F(3),
            KeyModifiers::NONE,
            KeyEventKind::Press,
        );
        app.on_event(Event::Paste("'/tmp/файл с пробелами.txt'".into()));
        assert_eq!(
            app.file_input.as_deref(),
            Some("'/tmp/файл с пробелами.txt'")
        );
        key(
            &mut app,
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        );
        assert!(app.file_input.is_none());
        assert_eq!(app.input, "черновик");
        assert_eq!(app.focus, Focus::Input);
    }
    use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers, kind: KeyEventKind) {
        app.on_event(Event::Key(KeyEvent::new_with_kind(code, modifiers, kind)));
    }

    #[test]
    fn history_keeps_real_authors_and_reads_legacy_own_messages() {
        let own_name = "Лексей: [ПК]";
        let text = "Привет: A\\B\tстрока\nещё ] строка";
        let log = format!(
            "[12:00:00] Я: старое сообщение\n[12:00:01] Друг: ответ\n[12:00:02] {}\n[12:00:03] {}\n",
            chat_record(true, own_name, text),
            chat_record(false, "Я", "это ник собеседника")
        );
        let lines = parse_chat_log(&log, "ТекущийНик");
        assert_eq!(lines.len(), 4);
        assert!(lines[0].mine);
        assert_eq!(lines[0].name, "ТекущийНик");
        assert!(!lines[1].mine);
        assert_eq!(lines[1].name, "Друг");
        assert!(lines[2].mine);
        assert_eq!(lines[2].name, own_name);
        assert_eq!(lines[2].text, text);
        assert!(!lines[3].mine);
        assert_eq!(lines[3].name, "Я");
    }

    #[test]
    fn chat_accepts_shift_unicode_and_repeat_but_ignores_release() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.focus = Focus::Input;
        for c in ['a', 'ж'] {
            key(
                &mut app,
                KeyCode::Char(c),
                KeyModifiers::SHIFT,
                KeyEventKind::Press,
            );
        }
        for c in [':', '!', '_'] {
            key(
                &mut app,
                KeyCode::Char(c),
                KeyModifiers::NONE,
                KeyEventKind::Press,
            );
        }
        assert_eq!(app.input, "AЖ:!_");
        for kind in [KeyEventKind::Press, KeyEventKind::Repeat] {
            key(&mut app, KeyCode::Backspace, KeyModifiers::NONE, kind);
        }
        key(
            &mut app,
            KeyCode::Char('я'),
            KeyModifiers::NONE,
            KeyEventKind::Repeat,
        );
        key(
            &mut app,
            KeyCode::Backspace,
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert_eq!(app.input, "AЖ:я");
    }

    #[test]
    fn unicode_message_cursor_edits_in_place_and_preserves_draft_while_browsing() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.on_action(Action::FocusInput);
        app.on_action(Action::Paste("А🙂界z".into()));
        app.on_action(Action::Left);
        app.on_action(Action::Left);
        app.on_action(Action::Insert(':'));
        assert_eq!(app.input, "А🙂:界z");
        app.on_action(Action::Backspace);
        app.on_action(Action::Delete);
        assert_eq!(app.input, "А🙂z");
        app.on_action(Action::Home);
        app.on_action(Action::Backspace);
        app.on_action(Action::Insert('X'));
        app.on_action(Action::End);
        app.on_action(Action::Paste("Ж".into()));
        assert_eq!(app.input, "XА🙂zЖ");
        app.on_action(Action::Cancel);
        app.on_action(Action::Up);
        assert_eq!(app.input, "XА🙂zЖ");
    }
    #[test]
    fn message_selection_stays_on_history_when_new_messages_arrive() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        for n in 0..40 {
            app.received_text("friend".into(), format!("message {n}"));
        }
        app.on_action(Action::Up);
        assert_eq!(app.chat_selected, Some(39));
        app.on_action(Action::PageUp);
        assert_eq!(app.chat_selected, Some(34));
        app.received_text("friend".into(), "new message".into());
        assert_eq!(app.chat_selected, Some(34));
        app.on_action(Action::Home);
        assert_eq!(app.chat_selected, Some(0));
        app.on_action(Action::Down);
        assert_eq!(app.chat_selected, Some(1));
        app.on_action(Action::End);
        assert_eq!(app.chat_selected, Some(40));
    }
    #[test]
    fn repeating_backspace_works_in_address_and_settings_fields() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Connect;
        app.conn_input = "адрес123".into();
        app.conn_cursor = app.conn_input.len();
        for _ in 0..3 {
            key(
                &mut app,
                KeyCode::Backspace,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            );
        }
        assert_eq!(app.conn_input, "адрес");
        app.open_settings();
        app.edit = Some((ROW_NAME, "Имя123".into()));
        app.edit_cursor = app.edit.as_ref().unwrap().1.len();
        for _ in 0..3 {
            key(
                &mut app,
                KeyCode::Backspace,
                KeyModifiers::NONE,
                KeyEventKind::Repeat,
            );
        }
        assert_eq!(app.edit.as_ref().unwrap().1, "Имя");
    }

    #[test]
    fn every_text_field_edits_at_a_unicode_cursor() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Connect;
        app.on_action(Action::Paste("А🙂界z".into()));
        app.on_action(Action::Left);
        app.on_action(Action::Left);
        app.on_action(Action::Insert(':'));
        assert_eq!(app.conn_input, "А🙂:界z");
        app.on_action(Action::Right);
        app.on_action(Action::Backspace);
        app.on_action(Action::Delete);
        assert_eq!(app.conn_input, "А🙂:");

        app.screen = Screen::Call;
        app.on_action(Action::SendFile);
        app.on_action(Action::Paste("/tmp/А🙂界z".into()));
        app.on_action(Action::Left);
        app.on_action(Action::Left);
        app.on_action(Action::Insert(':'));
        assert_eq!(app.file_input.as_deref(), Some("/tmp/А🙂:界z"));
        app.on_action(Action::Home);
        app.on_action(Action::Delete);
        assert_eq!(app.file_input.as_deref(), Some("tmp/А🙂:界z"));
        app.on_action(Action::End);
        app.on_action(Action::Backspace);
        assert_eq!(app.file_input.as_deref(), Some("tmp/А🙂:界"));
        app.on_action(Action::Cancel);

        app.open_settings();
        app.settings_sel = ROW_NAME;
        app.settings_toggle();
        app.on_action(Action::Home);
        app.on_action(Action::Paste("А🙂".into()));
        app.on_action(Action::Left);
        app.on_action(Action::Insert(':'));
        assert_eq!(app.edit.as_ref().unwrap().1, "А:🙂user");
        app.on_action(Action::Right);
        app.on_action(Action::Delete);
        assert_eq!(app.edit.as_ref().unwrap().1, "А:🙂ser");
    }

    #[test]
    fn recent_rooms_are_deduplicated_and_restore_the_connection_draft() {
        let mut app = App::for_test(Config::default());
        for (room, server) in [
            ("AX3P", "one:51900"),
            ("K7T2", "two:51900"),
            ("AX3P", "ONE:51900"),
        ] {
            app.handle_net(NetEvent::GroupEntered {
                room: room.into(),
                server: server.into(),
            });
        }
        assert_eq!(app.recent_rooms, ["AX3P@ONE:51900", "K7T2@two:51900"]);
        app.screen = Screen::Connect;
        app.focus = Focus::Input;
        app.conn_input = "черновик".into();
        app.conn_cursor = app.conn_input.len();
        app.on_action(Action::Up);
        assert_eq!(app.conn_input, "AX3P@ONE:51900");
        app.on_action(Action::Up);
        assert_eq!(app.conn_input, "K7T2@two:51900");
        app.on_action(Action::Down);
        assert_eq!(app.conn_input, "AX3P@ONE:51900");
        app.on_action(Action::Down);
        assert_eq!(app.conn_input, "черновик");
        assert_eq!(app.conn_history, None);
        app.on_action(Action::Click(Pane::Main, 1));
        assert_eq!(app.conn_input, "K7T2@two:51900");
        app.on_action(Action::Insert('!'));
        assert_eq!(app.conn_history, None);
        assert_eq!(app.conn_input, "K7T2@two:51900!");
    }

    #[test]
    fn settings_navigation_follows_sections_and_covers_every_row() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Settings;
        app.settings_sel = ROW_NAME;
        app.on_action(Action::Down);
        assert_eq!(app.settings_sel, ROW_AVATAR);
        app.settings_sel = ROW_AVATAR_CLEAR;
        app.on_action(Action::Down);
        assert_eq!(app.settings_sel, ROW_SERVER);
        app.on_action(Action::Up);
        assert_eq!(app.settings_sel, ROW_AVATAR_CLEAR);
        app.settings_sel = ROW_AUTO_UPDATE;
        app.on_action(Action::Down);
        assert_eq!(app.settings_sel, ROW_AUTO_UPDATE);
        let mut rows: Vec<usize> = SETTINGS_SECTIONS
            .iter()
            .flat_map(|(_, rows)| rows.iter().copied())
            .collect();
        rows.sort_unstable();
        assert_eq!(rows, (0..SETTINGS_ROWS).collect::<Vec<_>>());
    }

    #[test]
    fn avatar_detail_changes_live_from_cached_source_and_preserves_call_draft() {
        let original = crate::avatar::Avatar::identicon("source").resized(128);
        let cfg = Config {
            avatar: Some(original.resized(32)),
            avatar_original: Some(original),
            avatar_file: "/removed/image.png".into(),
            ..Default::default()
        };
        let mut app = App::for_test(cfg);
        app.screen = Screen::Call;
        app.input = "черновик".into();
        app.open_settings();
        app.settings_sel = ROW_AVATAR_RESOLUTION;
        app.settings_adjust(5);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.avatar_load.is_some() && std::time::Instant::now() < deadline {
            app.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(app.avatar_load.is_none());
        assert_eq!(app.cfg.avatar_resolution, 40);
        assert_eq!(app.avatar.side(), 40);
        assert_eq!(app.cfg.avatar_original.as_ref().unwrap().side(), 128);
        assert_eq!(app.session_screen(), Screen::Call);
        assert_eq!(app.input, "черновик");
    }

    #[test]
    fn settings_preserve_call_and_draft_and_follow_a_hangup() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.mode = Some(Mode::Joiner);
        app.input = "Черновик: Привет!".into();
        app.focus = Focus::Input;
        key(
            &mut app,
            KeyCode::F(2),
            KeyModifiers::NONE,
            KeyEventKind::Press,
        );
        assert_eq!(app.screen, Screen::Settings);
        assert_eq!(app.session_screen(), Screen::Call);
        key(
            &mut app,
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        );
        assert_eq!(app.screen, Screen::Call);
        assert_eq!(app.focus, Focus::Input);
        assert_eq!(app.input, "Черновик: Привет!");
        app.open_settings();
        app.handle_net(NetEvent::CallEnded("Друг вышел".into()));
        assert_eq!(app.screen, Screen::Settings);
        key(
            &mut app,
            KeyCode::Esc,
            KeyModifiers::NONE,
            KeyEventKind::Press,
        );
        assert_eq!(app.screen, Screen::Home);
    }

    #[test]
    fn text_selection_and_full_message_copy_extract_exact_source_text() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.focus = Focus::Pane(Pane::Main);
        app.chat.push(ChatLine {
            mine: false,
            name: "Друг".into(),
            text: "Привет, мир!\nВторая строка".into(),
            status: 3,
            attachment: None,
        });
        app.chat_selected = Some(0);
        app.toggle_text_selection();
        assert_eq!(app.selected_text().as_deref(), Some("Привет, мир!\nВторая строка"));
        app.text_sel = Some(crate::chat_links::TextSelection {
            message: 0,
            anchor: 10,
            focus: 6,
        });
        assert_eq!(app.selected_text().as_deref(), Some("ве"));
        app.text_sel = Some(crate::chat_links::TextSelection {
            message: 0,
            anchor: 14,
            focus: usize::MAX,
        });
        assert_eq!(app.selected_text().as_deref(), Some("мир!\nВторая строка"));
        app.on_action(Action::Cancel);
        assert!(app.text_sel.is_none());
        app.on_action(Action::CopyMessage);
        assert!(app.toast.as_ref().unwrap().0.starts_with("скопировано: Привет, мир!"));
    }

    #[test]
    fn ctrl_shift_c_copies_selection_and_does_not_quit() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.focus = Focus::Pane(Pane::Main);
        app.chat.push(ChatLine {
            mine: false,
            name: "Друг".into(),
            text: "выделенный текст".into(),
            status: 3,
            attachment: None,
        });
        app.chat_selected = Some(0);
        app.toggle_text_selection();
        app.text_sel = Some(crate::chat_links::TextSelection {
            message: 0,
            anchor: 0,
            focus: "выделенный".len(),
        });
        key(
            &mut app,
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            KeyEventKind::Press,
        );
        assert!(!app.quit);
        assert!(app.toast.as_ref().unwrap().0.contains("выделенный"));
        assert_eq!(app.selected_text().as_deref(), Some("выделенный"));
    }

    #[test]
    fn long_chat_text_is_written_to_a_private_file_and_sent_as_file() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        let (session, mut commands) = crate::net::Session::for_test();
        app.session = Some(session);
        let long = "строка\n".repeat(400);
        assert!(long.len() > crate::proto::TEXT_MAX);
        app.input = long.clone();
        app.input_cursor = app.input.len();
        app.send_chat();
        let path = match commands.try_recv().expect("file command") {
            crate::net::NetCmd::SendFile(path) => path,
            other => panic!("expected SendFile, got {other:?}"),
        };
        assert_eq!(std::fs::read_to_string(&path).unwrap(), long);
        assert!(app.input.is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn boundary_sized_text_still_uses_regular_chat_message() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        let (session, mut commands) = crate::net::Session::for_test();
        app.session = Some(session);
        app.input = "a".repeat(crate::proto::TEXT_MAX);
        app.send_chat();
        assert!(matches!(commands.try_recv(), Ok(crate::net::NetCmd::Text(_))));
        assert_eq!(app.chat.len(), 1);
    }

    #[test]
    fn pasting_more_than_text_limit_is_not_silently_dropped() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Call;
        app.focus = Focus::Input;
        let big = "x".repeat(crate::proto::TEXT_MAX + 10);
        app.on_action(Action::Paste(big.clone()));
        assert_eq!(app.input, big);
        app.input.clear();
        app.on_action(Action::Paste("y".repeat(LONG_TEXT_MAX + 1)));
        assert!(app.input.is_empty());
    }

    #[test]
    fn denoise_aggressiveness_cycles_in_settings() {
        let mut app = App::for_test(Config::default());
        app.screen = Screen::Settings;
        app.settings_sel = ROW_DENOISE;
        app.engine.params.set_noise_aggressiveness(1);
        app.on_action(Action::Right);
        assert_eq!(app.engine.params.noise_aggressiveness(), 2);
        app.on_action(Action::Left);
        assert_eq!(app.engine.params.noise_aggressiveness(), 1);
    }
}
