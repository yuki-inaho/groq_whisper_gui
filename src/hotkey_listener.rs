//! IME 非依存のグローバルキー入力 (Linux evdev)。
//!
//! X11/Wayland では IME (ibus 等) が全角モード時にキーを XIM/XFilterEvent 層で
//! 横取りし、winit/egui の `Key` イベントが発火しない。そこで `/dev/input/event*`
//! をカーネル層で直接読み取り、IME より下の層で物理キー押下を捕捉する。
//!
//! 責務分離 (SOLID):
//! - 純粋ロジック (`map_key` / `modifier_kind` / `HotkeyResolver` / `DeviceRegistry`): デバイス
//!   I/O に依存せず、モックイベント列で単体テストできる。
//! - 入力ノード源 (`DeviceSource` / `KeyReader`): ノードの列挙と blocking 読み取りだけを担う
//!   trait。実機は `EvdevSource`、テストは合成実装を注入する (DIP)。
//! - 監視スレッド (`Supervisor`): 定期的に再走査して、キーボードの接続・切断 (USB 再接続や
//!   input-remapper による仮想デバイスの再生成) に追従する。
//!
//! フォーカス判定と実アクションは呼び出し側 (app.rs) が行う。アプリにフォーカスが
//! ある時のみ発火させることで、グローバル誤爆を防ぐ (スコープ「アプリ使用中のみ」)。
//!
//! 暗黙の機能停止・暗黙 fallback の禁止:
//! - 接続状況の変化は必ず `KeyboardEvent` (`Attached` / `Detached` / `ScanFailed`) で
//!   呼び出し側へ通知する。スレッドが無言で終了することはない。
//! - 起動時に走査できない、またはノードがあるのに全て権限不足で開けない場合は明示的に
//!   `Err` を返し、呼び出し側がログを残した上で egui イベント経路へ切り替える。
//!
//! プライバシー: `KeyboardEvent::Hotkey` は利用者の打鍵そのもの。内容をログへ出さない。

use anyhow::{bail, Context, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use evdev::{Device, EventSummary, KeyCode};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// evdev で捕捉した物理キー押下を egui の論理キー + 修飾キーへ正規化したもの。
/// これにより app.rs 側は既存の `HotkeySet::trigger` / `is_quit_key` をそのまま
/// 再利用でき、egui イベント経路と evdev 経路でショートカット判定を共通化できる (DRY)。
///
/// `captured_at` は捕捉した時刻。ウィンドウが最小化されている間に溜まった古い打鍵を、
/// 呼び出し側が実行せず破棄するために使う。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawHotkey {
    pub key: egui::Key,
    pub modifiers: egui::Modifiers,
    pub captured_at: Instant,
}

/// listener が app へ送る通知。
///
/// プライバシー: `Hotkey` は利用者の打鍵そのもの。内容をログ・stderr・証跡へ出さないこと。
#[derive(Debug, Clone, PartialEq)]
pub enum KeyboardEvent {
    /// 捕捉した物理キー押下。
    Hotkey(RawHotkey),
    /// キーボードの監視を開始した (起動時の初期デバイスも含む)。`Hotkey` より先に届く。
    Attached { name: String, path: PathBuf },
    /// キーボードの読み取りが終了した (切断・読み取りエラー)。`Attached` と 1 対 1 に対応する。
    Detached {
        name: String,
        path: PathBuf,
        reason: String,
    },
    /// `/dev/input` の走査に失敗した。同じ理由が続く間は 1 回しか送らない。
    ScanFailed { reason: String },
}

/// evdev 監視スレッド群への入り口。ドロップすると監視スレッドは停止フラグまたは
/// `send` 失敗を検知して終了する (明示的なライフサイクル)。
pub struct KeyboardListener {
    receiver: Receiver<KeyboardEvent>,
    stop: Arc<AtomicBool>,
}

impl KeyboardListener {
    pub fn receiver(&self) -> &Receiver<KeyboardEvent> {
        &self.receiver
    }
}

impl Drop for KeyboardListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[derive(Debug, Clone, Copy)]
enum Modifier {
    Ctrl,
    Alt,
    Shift,
}

/// 修飾キーの押下状態を保持し、非修飾キーの「最初の押下」だけを `RawHotkey` に
/// 変換する純粋なステートマシン。デバイス I/O を持たないため単体テスト可能。
#[derive(Debug, Default)]
struct HotkeyResolver {
    ctrl: bool,
    alt: bool,
    shift: bool,
}

impl HotkeyResolver {
    /// デバイスを開いた時点で既に押されているキーから初期化する。押下中の修飾キーだけを
    /// 状態に反映し、それ以外のキーは無視する (開く前の非修飾キー押下では発火しない)。
    fn with_held(held: &[KeyCode]) -> Self {
        let mut resolver = Self::default();
        for modifier in held.iter().filter_map(|code| modifier_kind(*code)) {
            resolver.set_modifier(modifier, true);
        }
        resolver
    }

    /// evdev のキーイベントを 1 件処理する。
    /// `value`: 0=release, 1=press, 2=autorepeat (Linux input event の慣例)。
    ///
    /// - 修飾キー: press/release で状態を更新し、`None` を返す。
    /// - 非修飾キー: 最初の押下 (value==1) かつ対応する egui キーがある場合のみ
    ///   `RawHotkey` を返す。release / autorepeat は無視する (egui の repeat=false 相当)。
    fn on_key_event(&mut self, code: KeyCode, value: i32) -> Option<RawHotkey> {
        if let Some(modifier) = modifier_kind(code) {
            match value {
                1 => self.set_modifier(modifier, true),
                0 => self.set_modifier(modifier, false),
                _ => {}
            }
            return None;
        }

        if value != 1 {
            return None;
        }

        let key = map_key(code)?;
        Some(RawHotkey {
            key,
            modifiers: egui::Modifiers {
                alt: self.alt,
                ctrl: self.ctrl,
                shift: self.shift,
                mac_cmd: false,
                // 非 mac では command == ctrl (egui-winit の ModifiersChanged と整合)。
                command: self.ctrl,
            },
            captured_at: Instant::now(),
        })
    }

    fn set_modifier(&mut self, modifier: Modifier, pressed: bool) {
        match modifier {
            Modifier::Ctrl => self.ctrl = pressed,
            Modifier::Alt => self.alt = pressed,
            Modifier::Shift => self.shift = pressed,
        }
    }
}

fn modifier_kind(code: KeyCode) -> Option<Modifier> {
    match code {
        KeyCode::KEY_LEFTCTRL | KeyCode::KEY_RIGHTCTRL => Some(Modifier::Ctrl),
        KeyCode::KEY_LEFTALT | KeyCode::KEY_RIGHTALT => Some(Modifier::Alt),
        KeyCode::KEY_LEFTSHIFT | KeyCode::KEY_RIGHTSHIFT => Some(Modifier::Shift),
        _ => None,
    }
}

/// evdev の物理キーコードを egui の論理キーへ写像する。対応範囲は
/// `crate::hotkey::KeyCode` が表現できるショートカット用キー (Space/Enter/Escape/
/// Tab/Backspace/A-Z/F1-F12) に限定する。それ以外は `None`。
fn map_key(code: KeyCode) -> Option<egui::Key> {
    use egui::Key;
    Some(match code {
        KeyCode::KEY_SPACE => Key::Space,
        KeyCode::KEY_ENTER => Key::Enter,
        KeyCode::KEY_ESC => Key::Escape,
        KeyCode::KEY_TAB => Key::Tab,
        KeyCode::KEY_BACKSPACE => Key::Backspace,
        KeyCode::KEY_A => Key::A,
        KeyCode::KEY_B => Key::B,
        KeyCode::KEY_C => Key::C,
        KeyCode::KEY_D => Key::D,
        KeyCode::KEY_E => Key::E,
        KeyCode::KEY_F => Key::F,
        KeyCode::KEY_G => Key::G,
        KeyCode::KEY_H => Key::H,
        KeyCode::KEY_I => Key::I,
        KeyCode::KEY_J => Key::J,
        KeyCode::KEY_K => Key::K,
        KeyCode::KEY_L => Key::L,
        KeyCode::KEY_M => Key::M,
        KeyCode::KEY_N => Key::N,
        KeyCode::KEY_O => Key::O,
        KeyCode::KEY_P => Key::P,
        KeyCode::KEY_Q => Key::Q,
        KeyCode::KEY_R => Key::R,
        KeyCode::KEY_S => Key::S,
        KeyCode::KEY_T => Key::T,
        KeyCode::KEY_U => Key::U,
        KeyCode::KEY_V => Key::V,
        KeyCode::KEY_W => Key::W,
        KeyCode::KEY_X => Key::X,
        KeyCode::KEY_Y => Key::Y,
        KeyCode::KEY_Z => Key::Z,
        KeyCode::KEY_F1 => Key::F1,
        KeyCode::KEY_F2 => Key::F2,
        KeyCode::KEY_F3 => Key::F3,
        KeyCode::KEY_F4 => Key::F4,
        KeyCode::KEY_F5 => Key::F5,
        KeyCode::KEY_F6 => Key::F6,
        KeyCode::KEY_F7 => Key::F7,
        KeyCode::KEY_F8 => Key::F8,
        KeyCode::KEY_F9 => Key::F9,
        KeyCode::KEY_F10 => Key::F10,
        KeyCode::KEY_F11 => Key::F11,
        KeyCode::KEY_F12 => Key::F12,
        _ => return None,
    })
}

fn is_keyboard(device: &Device) -> bool {
    device
        .supported_keys()
        .is_some_and(|keys| keys.contains(KeyCode::KEY_SPACE) && keys.contains(KeyCode::KEY_A))
}

/// 入力ノードの同一性。`/dev/input/eventN` の inode (devtmpfs はノードを作り直すと
/// 別の inode になるため、同じ path でも別デバイスかどうかを判別できる)。
type NodeId = u64;

/// 同一ノードの「開く→即終了」を繰り返さないための再オープン間隔。
const REOPEN_BACKOFF: Duration = Duration::from_secs(5);

/// `DeviceRegistry` が path ごとに覚えている状態。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tracked {
    /// 読み取りスレッドが動作中のキーボード。
    Keyboard(NodeId),
    /// 開けたがキーボードではなかったノード。
    NotKeyboard(NodeId),
    /// 読み取りスレッドが終了したノード。同じ inode は `retry_at` まで再オープンしない。
    Exited { id: NodeId, retry_at: Instant },
}

/// どの path をいつ開き直すかだけを決める純粋な追跡表。I/O を持たず、時刻は引数で受ける。
///
/// open に失敗したノード (権限付与前の EACCES など) は記録しない。記録しなければ
/// 次回のスキャンで自然に再試行される。
#[derive(Debug, Default)]
struct DeviceRegistry {
    tracked: HashMap<PathBuf, Tracked>,
}

impl DeviceRegistry {
    /// スキャン結果から、今回 open を試すべき path を (スキャン順で) 返す。
    /// スキャンから消えた `NotKeyboard` / `Exited` の記録は忘れる。
    fn paths_to_probe(&mut self, scan: &[(PathBuf, NodeId)], now: Instant) -> Vec<PathBuf> {
        // `Keyboard` の記録はリーダー終了 (`release`) でのみ変わるため、消えても残す。
        self.tracked.retain(|path, tracked| {
            matches!(tracked, Tracked::Keyboard(_)) || scan.iter().any(|(seen, _)| seen == path)
        });

        scan.iter()
            .filter(|(path, id)| match self.tracked.get(path) {
                None => true,
                Some(Tracked::Keyboard(known) | Tracked::NotKeyboard(known)) => known != id,
                Some(Tracked::Exited {
                    id: exited,
                    retry_at,
                }) => exited != id || now >= *retry_at,
            })
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// 動作中のキーボードとして記録する。同じ (path, id) を既に追跡中なら false
    /// (重複リーダーを作らない)。
    fn record_keyboard(&mut self, path: &Path, id: NodeId) -> bool {
        if self.tracked.get(path) == Some(&Tracked::Keyboard(id)) {
            return false;
        }
        self.tracked
            .insert(path.to_path_buf(), Tracked::Keyboard(id));
        true
    }

    fn record_non_keyboard(&mut self, path: &Path, id: NodeId) {
        self.tracked
            .insert(path.to_path_buf(), Tracked::NotKeyboard(id));
    }

    /// リーダー終了を反映する。`Keyboard(id)` が一致したときだけ `Exited` へ置き換えて true。
    /// 置き換え済み (別 id) なら記録を変えず false。戻り値は表の更新有無だけを表す。
    fn release(&mut self, path: &Path, id: NodeId, now: Instant) -> bool {
        if self.tracked.get(path) != Some(&Tracked::Keyboard(id)) {
            return false;
        }
        self.tracked.insert(
            path.to_path_buf(),
            Tracked::Exited {
                id,
                retry_at: now + REOPEN_BACKOFF,
            },
        );
        true
    }
}

/// 1 件のキー入力。`value`: 0=release, 1=press, 2=autorepeat (Linux input event の慣例)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyInput {
    code: KeyCode,
    value: i32,
}

/// デバイスを開けなかった理由。どちらも記録・ログせず、次回のスキャンで再試行する。
#[derive(Debug)]
enum OpenError {
    /// 権限不足 (`input` グループ未所属、または udev の権限付与前)。
    PermissionDenied(String),
    /// それ以外 (ノードの消失、evdev デバイスではない等)。
    Other(String),
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied(detail) => write!(f, "permission denied: {detail}"),
            Self::Other(detail) => f.write_str(detail),
        }
    }
}

/// 開いたキーボード。`node` は開いた fd 自体の inode (path の再 stat ではない)。
/// `held_keys` は開いた時点で押されているキー (RV-05)。
struct OpenedKeyboard<R> {
    name: String,
    node: NodeId,
    reader: R,
    held_keys: Vec<KeyCode>,
}

/// blocking でキー入力を読む。`Err` は切断などの読み取り不能 (以後このリーダーは終了する)。
trait KeyReader: Send + 'static {
    fn read_keys(&mut self) -> Result<Vec<KeyInput>>;
}

/// `/dev/input` 相当の入力ノード源。実機は `EvdevSource`、テストは合成実装を注入する (DIP)。
trait DeviceSource: Send + 'static {
    type Reader: KeyReader;

    /// 現在あるノードと inode の一覧。ディレクトリを読めないときは `Err`。
    fn scan(&mut self) -> Result<Vec<(PathBuf, NodeId)>>;

    /// ノードを開く。`Ok(None)` はキーボードではないノード。
    fn open(&mut self, path: &Path) -> Result<Option<OpenedKeyboard<Self::Reader>>, OpenError>;
}

const INPUT_DIR: &str = "/dev/input";
const RESCAN_INTERVAL: Duration = Duration::from_secs(1);

/// `/dev/input` を走査してキーボードを開き、以後も定期的に再走査して接続・切断に追従する。
///
/// 起動時の走査だけは同期で行い、走査自体の失敗、またはノードが 1 つ以上あるのに全て
/// 権限不足で開けない場合は `Err` を返す。キーボードが 0 台でも `Ok` (後から接続されれば
/// `Attached` が届く)。
pub fn spawn_keyboard_listener() -> Result<KeyboardListener> {
    spawn_with_source(EvdevSource::new(INPUT_DIR), RESCAN_INTERVAL)
}

fn spawn_with_source<S: DeviceSource>(source: S, interval: Duration) -> Result<KeyboardListener> {
    let (events_tx, events_rx) = unbounded();
    let mut supervisor = Supervisor::new(source, events_tx);

    // 起動時の走査だけは同期で行い、利用できない場合は呼び出し側へ明示的に `Err` を返す。
    let stats = supervisor
        .scan_cycle()
        .context("failed to scan the input devices")?;
    if stats.every_node_denied() {
        bail!(
            "no readable input device: access was denied for all {} input nodes ({}); \
             add your user to the 'input' group: sudo usermod -aG input $USER, then re-login",
            stats.probed,
            stats.first_denial.as_deref().unwrap_or("permission denied"),
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    let supervisor_stop = Arc::clone(&stop);
    thread::Builder::new()
        .name("evdev-supervisor".to_owned())
        .spawn(move || supervisor.run(interval, &supervisor_stop))
        .context("failed to spawn the evdev supervisor thread")?;

    Ok(KeyboardListener {
        receiver: events_rx,
        stop,
    })
}

/// 読み取りスレッドから supervisor への終了通知。`Detached` を送るのは supervisor だけ (DRY)。
struct ReaderExit {
    path: PathBuf,
    node: NodeId,
    name: String,
    reason: String,
}

/// 1 台分の読み取りスレッドの本体。
struct ReaderTask<R> {
    reader: R,
    resolver: HotkeyResolver,
    path: PathBuf,
    node: NodeId,
    name: String,
    events: Sender<KeyboardEvent>,
    exits: Sender<ReaderExit>,
}

impl<R: KeyReader> ReaderTask<R> {
    /// 読み取りエラーで終了するときは `ReaderExit` を supervisor へ送る。
    /// app 側が切断済み (`send` 失敗) なら通知先がないので、そのまま終了する。
    fn run(mut self) {
        let reason = loop {
            let inputs = match self.reader.read_keys() {
                Ok(inputs) => inputs,
                Err(error) => break format!("{error:#}"),
            };
            for input in inputs {
                if let Some(hotkey) = self.resolver.on_key_event(input.code, input.value) {
                    if self.events.send(KeyboardEvent::Hotkey(hotkey)).is_err() {
                        return;
                    }
                }
            }
        };
        let _ = self.exits.send(ReaderExit {
            path: self.path,
            node: self.node,
            name: self.name,
            reason,
        });
    }
}

/// 1 回分の走査で試したノードの集計。
#[derive(Debug, Default)]
struct ScanStats {
    probed: usize,
    permission_denied: usize,
    first_denial: Option<String>,
}

impl ScanStats {
    fn record_failure(&mut self, error: &OpenError) {
        if matches!(error, OpenError::PermissionDenied(_)) {
            self.permission_denied += 1;
            self.first_denial.get_or_insert_with(|| error.to_string());
        }
    }

    /// ノードがあるのに 1 つも開けず、全てが権限不足だったとき true。
    fn every_node_denied(&self) -> bool {
        self.probed > 0 && self.permission_denied == self.probed
    }
}

/// 定期的に再走査して、キーボードの追加・消失に追従する監視スレッドの状態。
struct Supervisor<S: DeviceSource> {
    source: S,
    registry: DeviceRegistry,
    events: Sender<KeyboardEvent>,
    exit_tx: Sender<ReaderExit>,
    exit_rx: Receiver<ReaderExit>,
    /// 直近に報告した走査失敗の理由 (同じ理由を連続して送らないため)。
    last_scan_error: Option<String>,
    /// app 側が受信を止めた (送信失敗)。以後は何も開かず終了する。
    closed: bool,
}

impl<S: DeviceSource> Supervisor<S> {
    fn new(source: S, events: Sender<KeyboardEvent>) -> Self {
        let (exit_tx, exit_rx) = unbounded();
        Self {
            source,
            registry: DeviceRegistry::default(),
            events,
            exit_tx,
            exit_rx,
            last_scan_error: None,
            closed: false,
        }
    }

    fn emit(&mut self, event: KeyboardEvent) {
        if self.events.send(event).is_err() {
            self.closed = true;
        }
    }

    /// 1 回分の走査と open。`Err` は走査自体の失敗 (open の失敗は記録せず次回再試行する)。
    fn scan_cycle(&mut self) -> Result<ScanStats> {
        let scanned = self.source.scan()?;
        let ids: HashMap<&Path, NodeId> = scanned
            .iter()
            .map(|(path, id)| (path.as_path(), *id))
            .collect();

        let mut stats = ScanStats::default();
        for path in self.registry.paths_to_probe(&scanned, Instant::now()) {
            if self.closed {
                break;
            }
            stats.probed += 1;
            match self.source.open(&path) {
                Ok(Some(opened)) => self.attach(path, opened),
                Ok(None) => self
                    .registry
                    .record_non_keyboard(&path, ids[path.as_path()]),
                Err(error) => stats.record_failure(&error),
            }
        }
        Ok(stats)
    }

    fn attach(&mut self, path: PathBuf, opened: OpenedKeyboard<S::Reader>) {
        let OpenedKeyboard {
            name,
            node,
            reader,
            held_keys,
        } = opened;
        if !self.registry.record_keyboard(&path, node) {
            // 同じノードを既に追跡中。開き直したデバイスはここで破棄する (重複リーダーを作らない)。
            return;
        }

        // `Attached` はリーダー起動より先に送る (`Hotkey` より必ず先に届く)。
        self.emit(KeyboardEvent::Attached {
            name: name.clone(),
            path: path.clone(),
        });
        let task = ReaderTask {
            reader,
            resolver: HotkeyResolver::with_held(&held_keys),
            path: path.clone(),
            node,
            name: name.clone(),
            events: self.events.clone(),
            exits: self.exit_tx.clone(),
        };
        let spawned = thread::Builder::new()
            .name(format!("evdev-{}", path.display()))
            .spawn(move || task.run());
        if let Err(error) = spawned {
            // 起動できなかったリーダーも `Attached` と対にして `Detached` で報告する。
            self.handle_exit(ReaderExit {
                path,
                node,
                name,
                reason: format!("failed to start the reader thread: {error}"),
            });
        }
    }

    /// リーダー終了ごとに必ず `Detached` を 1 回送る (置き換え済みノードの旧リーダーも含む。
    /// app 側の監視台数を正しく減らすため)。`release` の戻り値は表の更新有無でしかなく、
    /// 送信可否には使わない。
    fn handle_exit(&mut self, exit: ReaderExit) {
        self.registry.release(&exit.path, exit.node, Instant::now());
        self.emit(KeyboardEvent::Detached {
            name: exit.name,
            path: exit.path,
            reason: exit.reason,
        });
    }

    fn drain_exits(&mut self) {
        while let Ok(exit) = self.exit_rx.try_recv() {
            self.handle_exit(exit);
        }
    }

    fn report_scan_failure(&mut self, error: &anyhow::Error) {
        let reason = format!("{error:#}");
        if self.last_scan_error.as_deref() == Some(reason.as_str()) {
            return;
        }
        self.last_scan_error = Some(reason.clone());
        self.emit(KeyboardEvent::ScanFailed { reason });
    }

    /// 停止フラグが立つか app 側が受信を止めるまで、再走査を繰り返す。
    fn run(mut self, interval: Duration, stop: &AtomicBool) {
        while !self.closed && !stop.load(Ordering::Acquire) {
            self.drain_exits();
            match self.scan_cycle() {
                Ok(_) => self.last_scan_error = None,
                Err(error) => self.report_scan_failure(&error),
            }
            // リーダーの終了にはすぐ反応して再走査し (再接続を速やかに拾う)、
            // 何も無ければ `interval` ごとに再走査する。
            if let Ok(exit) = self.exit_rx.recv_timeout(interval) {
                self.handle_exit(exit);
            }
        }
    }
}

/// 実機 (evdev) の入力ノード源。`dir` は通常 `/dev/input`。
struct EvdevSource {
    dir: PathBuf,
}

impl EvdevSource {
    fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
}

struct EvdevReader {
    device: Device,
}

impl KeyReader for EvdevReader {
    fn read_keys(&mut self) -> Result<Vec<KeyInput>> {
        loop {
            match self.device.fetch_events() {
                Ok(events) => {
                    return Ok(events
                        .filter_map(|event| match event.destructure() {
                            EventSummary::Key(_, code, value) => Some(KeyInput { code, value }),
                            _ => None,
                        })
                        .collect());
                }
                // シグナルで中断されただけ。切断とは扱わず再試行する。
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    return Err(anyhow::Error::new(error).context("failed to read evdev events"))
                }
            }
        }
    }
}

impl DeviceSource for EvdevSource {
    type Reader = EvdevReader;

    fn scan(&mut self) -> Result<Vec<(PathBuf, NodeId)>> {
        let entries = fs::read_dir(&self.dir)
            .with_context(|| format!("failed to read {}", self.dir.display()))?;
        let mut nodes = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to list {}", self.dir.display()))?;
            if !entry.file_name().to_string_lossy().starts_with("event") {
                continue;
            }
            // 列挙から stat までの間にノードが消えた競合は、そのエントリだけを除外する。
            // 次回の走査で再評価されるため、これは暗黙の握りつぶしではなく仕様。
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            nodes.push((entry.path(), metadata.ino()));
        }
        nodes.sort();
        Ok(nodes)
    }

    fn open(&mut self, path: &Path) -> Result<Option<OpenedKeyboard<EvdevReader>>, OpenError> {
        // 読み取りしかしないので read-only で開く。inode は path の再 stat ではなく開いた fd
        // 自体から取る (スキャンと open の間にノードが入れ替わる競合でも取り違えない)。
        let file = fs::File::open(path).map_err(|error| classify_open_error(path, &error))?;
        let node = file
            .metadata()
            .map_err(|error| classify_open_error(path, &error))?
            .ino();
        let device = Device::try_from(file).map_err(|error| classify_open_error(path, &error))?;
        if !is_keyboard(&device) {
            return Ok(None);
        }

        let name = device
            .name()
            .map_or_else(|| path.display().to_string(), str::to_owned);
        // 失敗は握りつぶさない。`Err` にして次回のスキャンで開き直す。
        let held_keys = device
            .get_key_state()
            .map_err(|error| {
                OpenError::Other(format!(
                    "failed to read the key state of {}: {error}",
                    path.display()
                ))
            })?
            .iter()
            .collect();
        Ok(Some(OpenedKeyboard {
            name,
            node,
            reader: EvdevReader { device },
            held_keys,
        }))
    }
}

fn classify_open_error(path: &Path, error: &io::Error) -> OpenError {
    let detail = format!("{}: {error}", path.display());
    if error.kind() == io::ErrorKind::PermissionDenied {
        OpenError::PermissionDenied(detail)
    } else {
        OpenError::Other(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use crossbeam_channel::{RecvTimeoutError, TryRecvError};
    use eframe::egui::Key;
    use evdev::uinput::VirtualDevice;
    use evdev::AttributeSet;
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Mutex, MutexGuard};

    #[test]
    fn space_press_emits_space_without_modifiers() {
        let mut resolver = HotkeyResolver::default();
        let hotkey = resolver
            .on_key_event(KeyCode::KEY_SPACE, 1)
            .expect("space press");
        assert_eq!(hotkey.key, Key::Space);
        assert_eq!(hotkey.modifiers, egui::Modifiers::default());
    }

    #[test]
    fn release_and_autorepeat_are_ignored() {
        let mut resolver = HotkeyResolver::default();
        assert_eq!(resolver.on_key_event(KeyCode::KEY_SPACE, 0), None); // release
        assert_eq!(resolver.on_key_event(KeyCode::KEY_SPACE, 2), None); // autorepeat
    }

    #[test]
    fn escape_maps_to_escape() {
        let mut resolver = HotkeyResolver::default();
        let hotkey = resolver
            .on_key_event(KeyCode::KEY_ESC, 1)
            .expect("esc press");
        assert_eq!(hotkey.key, Key::Escape);
    }

    #[test]
    fn ctrl_is_tracked_and_released() {
        let mut resolver = HotkeyResolver::default();
        // Ctrl 押下は単体ではアクションを生まない。
        assert_eq!(resolver.on_key_event(KeyCode::KEY_LEFTCTRL, 1), None);
        let with_ctrl = resolver.on_key_event(KeyCode::KEY_S, 1).expect("ctrl+s");
        assert_eq!(with_ctrl.key, Key::S);
        assert!(with_ctrl.modifiers.ctrl);
        assert!(with_ctrl.modifiers.command);
        // Ctrl 解放後は修飾なしに戻る。
        assert_eq!(resolver.on_key_event(KeyCode::KEY_LEFTCTRL, 0), None);
        let without_ctrl = resolver.on_key_event(KeyCode::KEY_S, 1).expect("s");
        assert!(!without_ctrl.modifiers.ctrl);
    }

    #[test]
    fn unmapped_key_returns_none() {
        let mut resolver = HotkeyResolver::default();
        assert_eq!(resolver.on_key_event(KeyCode::KEY_CAPSLOCK, 1), None);
    }

    #[test]
    fn modifier_only_press_does_not_emit() {
        let mut resolver = HotkeyResolver::default();
        assert_eq!(resolver.on_key_event(KeyCode::KEY_LEFTSHIFT, 1), None);
        assert_eq!(resolver.on_key_event(KeyCode::KEY_RIGHTALT, 1), None);
    }

    #[test]
    fn resolver_starts_with_held_modifiers() {
        let mut resolver = HotkeyResolver::with_held(&[KeyCode::KEY_LEFTCTRL]);
        let with_ctrl = resolver
            .on_key_event(KeyCode::KEY_SPACE, 1)
            .expect("ctrl+space");
        assert_eq!(with_ctrl.key, Key::Space);
        assert!(with_ctrl.modifiers.ctrl);
        assert!(with_ctrl.modifiers.command);
        // 初期化で入れた押下状態も、通常の解放イベントで解除される。
        assert_eq!(resolver.on_key_event(KeyCode::KEY_LEFTCTRL, 0), None);
        let without_ctrl = resolver.on_key_event(KeyCode::KEY_SPACE, 1).expect("space");
        assert!(!without_ctrl.modifiers.ctrl);
    }

    #[test]
    fn resolver_with_held_non_modifier_is_ignored() {
        let mut resolver = HotkeyResolver::with_held(&[KeyCode::KEY_A, KeyCode::KEY_SPACE]);
        let hotkey = resolver.on_key_event(KeyCode::KEY_SPACE, 1).expect("space");
        assert_eq!(hotkey.modifiers, egui::Modifiers::default());
    }

    #[test]
    fn hotkey_records_capture_time() {
        let mut resolver = HotkeyResolver::default();
        let before = Instant::now();
        let hotkey = resolver.on_key_event(KeyCode::KEY_SPACE, 1).expect("space");
        let after = Instant::now();
        assert!(
            before <= hotkey.captured_at && hotkey.captured_at <= after,
            "captured_at must be the time of capture"
        );
    }

    // ---- DeviceRegistry (純粋な追跡ロジック) ----

    fn node(name: &str) -> PathBuf {
        PathBuf::from(format!("/dev/input/{name}"))
    }

    fn scan_of(entries: &[(&str, NodeId)]) -> Vec<(PathBuf, NodeId)> {
        entries.iter().map(|(name, id)| (node(name), *id)).collect()
    }

    #[test]
    fn registry_probes_new_paths() {
        let mut registry = DeviceRegistry::default();
        let probe =
            registry.paths_to_probe(&scan_of(&[("event0", 1), ("event1", 2)]), Instant::now());
        assert_eq!(probe, vec![node("event0"), node("event1")]);
    }

    #[test]
    fn registry_skips_tracked_keyboard_with_same_node() {
        let mut registry = DeviceRegistry::default();
        assert!(registry.record_keyboard(&node("event0"), 1));
        let probe = registry.paths_to_probe(&scan_of(&[("event0", 1)]), Instant::now());
        assert!(
            probe.is_empty(),
            "tracked keyboard must not be reopened: {probe:?}"
        );
    }

    #[test]
    fn registry_skips_tracked_non_keyboard_with_same_node() {
        let mut registry = DeviceRegistry::default();
        registry.record_non_keyboard(&node("event1"), 2);
        let probe = registry.paths_to_probe(&scan_of(&[("event1", 2)]), Instant::now());
        assert!(
            probe.is_empty(),
            "known non-keyboard must not be reopened: {probe:?}"
        );
    }

    #[test]
    fn registry_reprobes_path_when_node_changes() {
        let mut registry = DeviceRegistry::default();
        assert!(registry.record_keyboard(&node("event0"), 1));
        registry.record_non_keyboard(&node("event1"), 2);
        let probe =
            registry.paths_to_probe(&scan_of(&[("event0", 10), ("event1", 20)]), Instant::now());
        assert_eq!(probe, vec![node("event0"), node("event1")]);
    }

    #[test]
    fn registry_forgets_vanished_non_keyboard() {
        let mut registry = DeviceRegistry::default();
        registry.record_non_keyboard(&node("event1"), 2);
        let now = Instant::now();
        assert!(registry.paths_to_probe(&scan_of(&[]), now).is_empty());
        // 消えた記録は忘れているので、同じ path・同じ inode で再出現しても probe 対象になる。
        let probe = registry.paths_to_probe(&scan_of(&[("event1", 2)]), now);
        assert_eq!(probe, vec![node("event1")]);
    }

    #[test]
    fn registry_forgets_vanished_exited_path() {
        let mut registry = DeviceRegistry::default();
        let now = Instant::now();
        assert!(registry.record_keyboard(&node("event0"), 1));
        assert!(registry.release(&node("event0"), 1, now));
        assert!(registry.paths_to_probe(&scan_of(&[]), now).is_empty());
        // バックオフ中でも、いったん消えた path は忘れているので即 probe される。
        let probe = registry.paths_to_probe(&scan_of(&[("event0", 1)]), now);
        assert_eq!(probe, vec![node("event0")]);
    }

    #[test]
    fn registry_release_ignores_replaced_node() {
        let mut registry = DeviceRegistry::default();
        let now = Instant::now();
        assert!(registry.record_keyboard(&node("event0"), 1));
        // 同じ path に別 inode のキーボードが開き直された (旧リーダーはまだ生きている)。
        assert!(registry.record_keyboard(&node("event0"), 2));
        // 旧リーダーの終了: 置き換え済みなので表は変えない。
        assert!(!registry.release(&node("event0"), 1, now));
        let later = now + REOPEN_BACKOFF * 2;
        let probe = registry.paths_to_probe(&scan_of(&[("event0", 2)]), later);
        assert!(
            probe.is_empty(),
            "replacement keyboard must stay tracked: {probe:?}"
        );
    }

    #[test]
    fn registry_release_backs_off_same_node() {
        let mut registry = DeviceRegistry::default();
        let t0 = Instant::now();
        assert!(registry.record_keyboard(&node("event0"), 1));
        assert!(registry.release(&node("event0"), 1, t0));
        let scan = scan_of(&[("event0", 1)]);
        assert!(registry.paths_to_probe(&scan, t0).is_empty());
        let just_before = t0 + REOPEN_BACKOFF - Duration::from_millis(1);
        assert!(registry.paths_to_probe(&scan, just_before).is_empty());
        let probe = registry.paths_to_probe(&scan, t0 + REOPEN_BACKOFF);
        assert_eq!(probe, vec![node("event0")]);
    }

    #[test]
    fn registry_reprobes_exited_path_immediately_when_node_changes() {
        let mut registry = DeviceRegistry::default();
        let t0 = Instant::now();
        assert!(registry.record_keyboard(&node("event0"), 1));
        assert!(registry.release(&node("event0"), 1, t0));
        // 同じ path に新しい inode (キーボード再接続) が現れたら、バックオフを待たず probe する。
        let probe = registry.paths_to_probe(&scan_of(&[("event0", 2)]), t0);
        assert_eq!(probe, vec![node("event0")]);
    }

    #[test]
    fn registry_rejects_duplicate_keyboard_record() {
        let mut registry = DeviceRegistry::default();
        assert!(registry.record_keyboard(&node("event0"), 1));
        assert!(!registry.record_keyboard(&node("event0"), 1));
        assert!(registry.record_keyboard(&node("event0"), 2));
    }

    #[test]
    fn registry_does_not_remember_failed_open() {
        let mut registry = DeviceRegistry::default();
        let scan = scan_of(&[("event0", 1)]);
        let now = Instant::now();
        assert_eq!(registry.paths_to_probe(&scan, now), vec![node("event0")]);
        // open に失敗したので何も記録しない → 次回も probe 対象のまま。
        assert_eq!(registry.paths_to_probe(&scan, now), vec![node("event0")]);
    }

    // ---- 監視スレッド (合成デバイスによる結合テスト) ----
    //
    // 待機はすべてイベント駆動 (`recv_timeout` の上限 `WAIT`)。固定 sleep で結果を待たない。

    const WAIT: Duration = Duration::from_secs(2);
    const FAST_RESCAN: Duration = Duration::from_millis(20);

    /// 合成キーボードへ流す 1 回分の読み取り結果。`Err` は切断などの読み取りエラー。
    type KeyBatch = Result<Vec<KeyInput>, String>;

    fn press(code: KeyCode) -> KeyBatch {
        Ok(vec![KeyInput { code, value: 1 }])
    }

    /// 生きている `FakeReader` の数を数える (破棄されたリーダーは数えない)。
    struct ReaderCount(Arc<AtomicUsize>);

    impl ReaderCount {
        fn track(counter: &Arc<AtomicUsize>) -> Self {
            counter.fetch_add(1, Ordering::SeqCst);
            Self(Arc::clone(counter))
        }
    }

    impl Drop for ReaderCount {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct FakeReader {
        batches: Receiver<KeyBatch>,
        _alive: ReaderCount,
    }

    impl KeyReader for FakeReader {
        fn read_keys(&mut self) -> Result<Vec<KeyInput>> {
            match self.batches.recv() {
                Ok(Ok(keys)) => Ok(keys),
                Ok(Err(reason)) => Err(anyhow!(reason)),
                Err(_) => Err(anyhow!("fake device closed")),
            }
        }
    }

    #[derive(Clone)]
    enum FakeNodeKind {
        Keyboard {
            name: String,
            held: Vec<KeyCode>,
            batches: Receiver<KeyBatch>,
        },
        NotKeyboard,
        PermissionDenied,
        OpenFails,
    }

    struct FakeNode {
        /// スキャンが報告する inode。
        id: NodeId,
        /// 指定すると、`open` が返す (開いた fd の) inode だけをこの値に上書きする。
        open_id: Option<NodeId>,
        kind: FakeNodeKind,
    }

    #[derive(Default)]
    struct FakeWorldState {
        nodes: BTreeMap<PathBuf, FakeNode>,
        scan_failure: Option<String>,
        open_calls: HashMap<PathBuf, usize>,
        live_readers: Arc<AtomicUsize>,
        /// 直近のスキャン開始時点の生存リーダー数。監視スレッドは 1 本なので、スキャン開始時には
        /// 直前の周期 (open → attach → 重複デバイスの破棄) が完全に終わっている。
        live_readers_at_scan_start: usize,
    }

    /// テストと `FakeSource` が共有する「/dev/input の中身」。
    #[derive(Clone, Default)]
    struct FakeWorld(Arc<Mutex<FakeWorldState>>);

    impl FakeWorld {
        fn state(&self) -> MutexGuard<'_, FakeWorldState> {
            self.0.lock().expect("fake world lock")
        }

        fn set_node(&self, name: &str, id: NodeId, kind: FakeNodeKind) {
            let open_id = None;
            self.state()
                .nodes
                .insert(node(name), FakeNode { id, open_id, kind });
        }

        /// スキャンが報告する inode だけを変える (ノード自体は同じ)。
        fn set_scan_id(&self, name: &str, id: NodeId) {
            self.state()
                .nodes
                .get_mut(&node(name))
                .expect("node exists")
                .id = id;
        }

        /// `open` が返す inode だけを上書きする (スキャンと open の間の入れ替わりの再現用)。
        fn override_open_id(&self, name: &str, id: NodeId) {
            self.state()
                .nodes
                .get_mut(&node(name))
                .expect("node exists")
                .open_id = Some(id);
        }

        fn live_readers(&self) -> usize {
            self.state().live_readers.load(Ordering::SeqCst)
        }

        /// 直近のスキャン開始時点の生存リーダー数。周期の途中 (open 済みで破棄前の重複デバイス)
        /// を観測してしまわないよう、周期の境界で取った値を返す。
        fn live_readers_at_last_scan_start(&self) -> usize {
            self.state().live_readers_at_scan_start
        }

        /// キーボードを接続する。同じ `name` に別の `id` で呼ぶと、ノードの入れ替わりになる。
        /// 戻り値はそのキーボードへのキー入力の送り口 (ドロップすると切断扱い)。
        fn connect_keyboard(&self, name: &str, id: NodeId, device_name: &str) -> Sender<KeyBatch> {
            self.connect_keyboard_holding(name, id, device_name, &[])
        }

        fn connect_keyboard_holding(
            &self,
            name: &str,
            id: NodeId,
            device_name: &str,
            held: &[KeyCode],
        ) -> Sender<KeyBatch> {
            let (keys, batches) = unbounded();
            let kind = FakeNodeKind::Keyboard {
                name: device_name.to_owned(),
                held: held.to_vec(),
                batches,
            };
            self.set_node(name, id, kind);
            keys
        }

        fn disconnect(&self, name: &str) {
            self.state().nodes.remove(&node(name));
        }

        fn set_scan_failure(&self, reason: Option<&str>) {
            self.state().scan_failure = reason.map(str::to_owned);
        }

        fn open_calls(&self, name: &str) -> usize {
            self.state()
                .open_calls
                .get(&node(name))
                .copied()
                .unwrap_or(0)
        }
    }

    /// ドロップされたことをテストへ知らせる (監視スレッド終了の観測用)。
    struct DropSignal(Sender<()>);

    impl Drop for DropSignal {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    struct FakeSource {
        world: FakeWorld,
        scans: Sender<()>,
        _dropped: DropSignal,
    }

    impl DeviceSource for FakeSource {
        type Reader = FakeReader;

        fn scan(&mut self) -> Result<Vec<(PathBuf, NodeId)>> {
            // スキャン開始を通知する。テスト側が受信を止めていても動作には影響させない。
            let _ = self.scans.send(());
            let mut state = self.world.state();
            state.live_readers_at_scan_start = state.live_readers.load(Ordering::SeqCst);
            if let Some(reason) = &state.scan_failure {
                bail!("{reason}");
            }
            Ok(state
                .nodes
                .iter()
                .map(|(path, node)| (path.clone(), node.id))
                .collect())
        }

        fn open(&mut self, path: &Path) -> Result<Option<OpenedKeyboard<FakeReader>>, OpenError> {
            let mut state = self.world.state();
            *state.open_calls.entry(path.to_path_buf()).or_default() += 1;
            let node = state
                .nodes
                .get(path)
                .ok_or_else(|| OpenError::Other("node vanished before open".into()))?;
            match &node.kind {
                FakeNodeKind::Keyboard {
                    name,
                    held,
                    batches,
                } => Ok(Some(OpenedKeyboard {
                    name: name.clone(),
                    node: node.open_id.unwrap_or(node.id),
                    reader: FakeReader {
                        batches: batches.clone(),
                        _alive: ReaderCount::track(&state.live_readers),
                    },
                    held_keys: held.clone(),
                })),
                FakeNodeKind::NotKeyboard => Ok(None),
                FakeNodeKind::PermissionDenied => {
                    Err(OpenError::PermissionDenied("fake EACCES".into()))
                }
                FakeNodeKind::OpenFails => Err(OpenError::Other("fake open failure".into())),
            }
        }
    }

    /// テスト側から監視スレッドを観測するための受信口。
    struct Probes {
        scans: Receiver<()>,
        dropped: Receiver<()>,
    }

    impl Probes {
        /// 今から `count` 回分のスキャンが完了するまで待つ。
        /// 溜まっている古い開始通知を捨て、さらに 1 回分多く開始を待つことで、
        /// 直前のスキャンの結果イベントまで送信済みであることを保証する。
        fn wait_scans(&self, count: usize) {
            while self.scans.try_recv().is_ok() {}
            for _ in 0..=count {
                self.scans
                    .recv_timeout(WAIT)
                    .expect("supervisor must keep scanning");
            }
        }
    }

    fn fake_source(world: &FakeWorld) -> (FakeSource, Probes) {
        let (scans_tx, scans) = unbounded();
        let (dropped_tx, dropped) = unbounded();
        let source = FakeSource {
            world: world.clone(),
            scans: scans_tx,
            _dropped: DropSignal(dropped_tx),
        };
        (source, Probes { scans, dropped })
    }

    fn spawn_fake(world: &FakeWorld) -> (KeyboardListener, Probes) {
        let (source, probes) = fake_source(world);
        let listener = spawn_with_source(source, FAST_RESCAN).expect("spawn_with_source");
        (listener, probes)
    }

    fn next_event(listener: &KeyboardListener) -> KeyboardEvent {
        listener
            .receiver()
            .recv_timeout(WAIT)
            .expect("timed out waiting for a keyboard event")
    }

    fn expect_attached(listener: &KeyboardListener, device_name: &str, path_name: &str) {
        match next_event(listener) {
            KeyboardEvent::Attached { name, path } => {
                assert_eq!(name, device_name);
                assert_eq!(path, node(path_name));
            }
            other => panic!("expected Attached({device_name}), got {other:?}"),
        }
    }

    /// `Detached` を待ち、その理由を返す。
    fn expect_detached(listener: &KeyboardListener, device_name: &str, path_name: &str) -> String {
        match next_event(listener) {
            KeyboardEvent::Detached { name, path, reason } => {
                assert_eq!(name, device_name);
                assert_eq!(path, node(path_name));
                reason
            }
            other => panic!("expected Detached({device_name}), got {other:?}"),
        }
    }

    fn expect_hotkey(listener: &KeyboardListener) -> RawHotkey {
        match next_event(listener) {
            KeyboardEvent::Hotkey(hotkey) => hotkey,
            other => panic!("expected Hotkey, got {other:?}"),
        }
    }

    fn assert_no_event(listener: &KeyboardListener) {
        match listener.receiver().try_recv() {
            Err(TryRecvError::Empty) => {}
            other => panic!("no further event expected, got {other:?}"),
        }
    }

    #[test]
    fn listener_reports_initial_keyboard_attached() {
        let world = FakeWorld::default();
        let _keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, _probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");
    }

    #[test]
    fn listener_sends_attached_before_hotkey() {
        let world = FakeWorld::default();
        let keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        // 開く前から押下がキューにある状態でも、Attached が先に届くこと。
        keys.send(press(KeyCode::KEY_SPACE)).unwrap();
        let (listener, _probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");
        assert_eq!(expect_hotkey(&listener).key, Key::Space);
    }

    #[test]
    fn listener_forwards_hotkey_from_keyboard() {
        let world = FakeWorld::default();
        let keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, _probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        let sent_at = Instant::now();
        keys.send(press(KeyCode::KEY_SPACE)).unwrap();
        let hotkey = expect_hotkey(&listener);
        assert_eq!(hotkey.key, Key::Space);
        assert_eq!(hotkey.modifiers, egui::Modifiers::default());
        assert!(hotkey.captured_at >= sent_at);
    }

    #[test]
    fn listener_applies_held_modifiers_of_opened_keyboard() {
        let world = FakeWorld::default();
        let keys = world.connect_keyboard_holding(
            "event3",
            100,
            "Fake Keyboard",
            &[KeyCode::KEY_LEFTCTRL],
        );
        let (listener, _probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        keys.send(press(KeyCode::KEY_SPACE)).unwrap();
        let hotkey = expect_hotkey(&listener);
        assert!(hotkey.modifiers.ctrl, "held Ctrl must be applied (RV-05)");
    }

    /// ユーザー不具合の回帰テスト: キーボードが切断され、同じ path に新しい inode で再接続
    /// されたあとも、ホットキーが届くこと (旧実装は起動時 1 回しか列挙せず、再接続を検出できない)。
    #[test]
    fn listener_reports_detach_and_reopens_reconnected_keyboard() {
        let world = FakeWorld::default();
        let first = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, _probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        // USB 切断: 読み取りエラー + ノード消失。
        first.send(Err("device removed".into())).unwrap();
        world.disconnect("event3");
        let reason = expect_detached(&listener, "Fake Keyboard", "event3");
        assert!(reason.contains("device removed"), "reason: {reason}");

        // 再接続: 同じ path・新しい inode。
        let second = world.connect_keyboard("event3", 101, "Fake Keyboard");
        expect_attached(&listener, "Fake Keyboard", "event3");
        second.send(press(KeyCode::KEY_SPACE)).unwrap();
        assert_eq!(expect_hotkey(&listener).key, Key::Space);
    }

    #[test]
    fn listener_sends_detached_for_replaced_node_reader() {
        let world = FakeWorld::default();
        let old = world.connect_keyboard("event3", 100, "Old Keyboard");
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Old Keyboard", "event3");

        // 旧リーダーが生きたまま、同じ path に別 inode のキーボードが現れる。
        let new = world.connect_keyboard("event3", 101, "New Keyboard");
        expect_attached(&listener, "New Keyboard", "event3");

        // 旧リーダーの終了でも Detached を 1 回送る (app 側の台数を正しく減らすため)。
        old.send(Err("old node gone".into())).unwrap();
        let reason = expect_detached(&listener, "Old Keyboard", "event3");
        assert!(reason.contains("old node gone"), "reason: {reason}");

        // 置き換え済みなので新リーダーは追跡され続け、余計な再オープンも起きない。
        new.send(press(KeyCode::KEY_SPACE)).unwrap();
        assert_eq!(expect_hotkey(&listener).key, Key::Space);
        probes.wait_scans(3);
        assert_no_event(&listener);
        assert_eq!(world.open_calls("event3"), 2);
    }

    #[test]
    fn listener_backs_off_when_reader_exits_on_unchanged_node() {
        let world = FakeWorld::default();
        let keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        // ノードはそのまま (同じ inode) でリーダーだけが終了する。
        keys.send(Err("read error".into())).unwrap();
        expect_detached(&listener, "Fake Keyboard", "event3");
        probes.wait_scans(5);
        assert_no_event(&listener);
        assert_eq!(
            world.open_calls("event3"),
            1,
            "same node must not be reopened within REOPEN_BACKOFF"
        );
    }

    /// 監視スレッドが同じ (path, inode) のキーボードを 2 回 open しても、`Attached` は 1 回・
    /// リーダーは 1 本のままであること (`record_keyboard` が false を返す経路。R3 の TOCTOU 対策)。
    #[test]
    fn listener_rejects_duplicate_reader_for_same_node() {
        let world = FakeWorld::default();
        let keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");
        assert_eq!(world.live_readers(), 1);

        // スキャンは別の inode を報告して再オープンを促すが、開いた fd の inode は追跡中と同じ。
        world.set_scan_id("event3", 101);
        world.override_open_id("event3", 100);
        probes.wait_scans(3);

        assert!(
            world.open_calls("event3") >= 2,
            "the node must have been probed again"
        );
        assert_no_event(&listener);
        // `live_readers()` は open 済みで破棄前の重複デバイスを一瞬数えうるため、周期の境界で取った値を見る。
        assert_eq!(
            world.live_readers_at_last_scan_start(),
            1,
            "the duplicate device must be dropped, not read"
        );

        // 追跡中の 1 本は動作を続ける。
        keys.send(press(KeyCode::KEY_SPACE)).unwrap();
        assert_eq!(expect_hotkey(&listener).key, Key::Space);
    }

    #[test]
    fn listener_picks_up_keyboard_added_after_start() {
        let world = FakeWorld::default();
        let _first = world.connect_keyboard("event3", 100, "First Keyboard");
        let (listener, _probes) = spawn_fake(&world);
        expect_attached(&listener, "First Keyboard", "event3");

        let second = world.connect_keyboard("event4", 200, "Second Keyboard");
        expect_attached(&listener, "Second Keyboard", "event4");
        second.send(press(KeyCode::KEY_A)).unwrap();
        assert_eq!(expect_hotkey(&listener).key, Key::A);
    }

    #[test]
    fn listener_ignores_non_keyboard_nodes() {
        let world = FakeWorld::default();
        world.set_node("event0", 1, FakeNodeKind::NotKeyboard);
        let _keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        probes.wait_scans(4);
        assert_no_event(&listener);
        assert_eq!(
            world.open_calls("event0"),
            1,
            "a known non-keyboard must not be reopened on every scan"
        );
    }

    #[test]
    fn listener_retries_node_whose_open_failed() {
        let world = FakeWorld::default();
        let _ready = world.connect_keyboard("event3", 100, "Ready Keyboard");
        world.set_node("event5", 5, FakeNodeKind::PermissionDenied);
        world.set_node("event6", 6, FakeNodeKind::OpenFails);
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Ready Keyboard", "event3");

        // 失敗は記録されず、毎回のスキャンで再試行される (失敗のログも出ない)。
        probes.wait_scans(3);
        assert_no_event(&listener);
        assert!(world.open_calls("event5") >= 2);
        assert!(world.open_calls("event6") >= 2);

        // 権限が付与された (同じ inode のまま開けるようになった)。
        let _late = world.connect_keyboard("event5", 5, "Late Keyboard");
        expect_attached(&listener, "Late Keyboard", "event5");
    }

    #[test]
    fn listener_reports_scan_failure_once_per_reason() {
        let world = FakeWorld::default();
        let _keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        world.set_scan_failure(Some("boom"));
        match next_event(&listener) {
            KeyboardEvent::ScanFailed { reason } => assert!(reason.contains("boom")),
            other => panic!("expected ScanFailed, got {other:?}"),
        }
        probes.wait_scans(3);
        assert_no_event(&listener);

        world.set_scan_failure(Some("bang"));
        match next_event(&listener) {
            KeyboardEvent::ScanFailed { reason } => assert!(reason.contains("bang")),
            other => panic!("expected ScanFailed, got {other:?}"),
        }
        probes.wait_scans(3);
        assert_no_event(&listener);

        // いったん復旧してから同じ理由で失敗したら、また 1 回報告する。
        world.set_scan_failure(None);
        probes.wait_scans(2);
        world.set_scan_failure(Some("bang"));
        match next_event(&listener) {
            KeyboardEvent::ScanFailed { reason } => assert!(reason.contains("bang")),
            other => panic!("expected ScanFailed, got {other:?}"),
        }
    }

    #[test]
    fn spawn_succeeds_without_keyboards_and_attaches_later() {
        let world = FakeWorld::default();
        world.set_node("event0", 1, FakeNodeKind::NotKeyboard);
        let (listener, probes) = spawn_fake(&world);

        probes.wait_scans(2);
        assert_no_event(&listener);

        let keys = world.connect_keyboard("event3", 100, "Late Keyboard");
        expect_attached(&listener, "Late Keyboard", "event3");
        keys.send(press(KeyCode::KEY_SPACE)).unwrap();
        assert_eq!(expect_hotkey(&listener).key, Key::Space);
    }

    #[test]
    fn spawn_fails_when_every_node_is_permission_denied() {
        let world = FakeWorld::default();
        world.set_node("event0", 1, FakeNodeKind::PermissionDenied);
        world.set_node("event1", 2, FakeNodeKind::PermissionDenied);
        let (source, _probes) = fake_source(&world);
        let Err(error) = spawn_with_source(source, FAST_RESCAN) else {
            panic!("spawn must fail when no node is readable");
        };
        let message = format!("{error:#}");
        assert!(
            message.contains("input"),
            "needs input-group guidance: {message}"
        );
    }

    #[test]
    fn spawn_fails_when_initial_scan_fails() {
        let world = FakeWorld::default();
        world.set_scan_failure(Some("cannot read input dir"));
        let (source, _probes) = fake_source(&world);
        let Err(error) = spawn_with_source(source, FAST_RESCAN) else {
            panic!("spawn must fail when the initial scan fails");
        };
        let message = format!("{error:#}");
        assert!(message.contains("cannot read input dir"), "{message}");
    }

    #[test]
    fn listener_stops_after_drop() {
        let world = FakeWorld::default();
        let _keys = world.connect_keyboard("event3", 100, "Fake Keyboard");
        let (listener, probes) = spawn_fake(&world);
        expect_attached(&listener, "Fake Keyboard", "event3");

        drop(listener);
        probes
            .dropped
            .recv_timeout(WAIT)
            .expect("supervisor must stop and drop its source after the listener is dropped");
    }

    // ---- EvdevSource (実デバイスを使わない範囲) ----

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "groq-whisper-listener-{label}-{}",
            std::process::id()
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).expect("clean scratch dir");
        }
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    #[test]
    fn evdev_source_scan_lists_event_nodes_with_inode() {
        let dir = scratch_dir("scan");
        fs::write(dir.join("event0"), b"").unwrap();
        fs::write(dir.join("event12"), b"").unwrap();
        fs::write(dir.join("mouse0"), b"").unwrap();
        let inode = |name: &str| fs::metadata(dir.join(name)).unwrap().ino();

        let nodes = EvdevSource::new(&dir).scan().expect("scan");
        assert_eq!(
            nodes,
            vec![
                (dir.join("event0"), inode("event0")),
                (dir.join("event12"), inode("event12")),
            ]
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn evdev_source_scan_reports_unreadable_directory() {
        let dir = std::env::temp_dir().join(format!(
            "groq-whisper-listener-missing-{}",
            std::process::id()
        ));
        let error = EvdevSource::new(&dir)
            .scan()
            .expect_err("a missing directory must be an error, not an empty scan");
        let message = format!("{error:#}");
        assert!(message.contains(&dir.display().to_string()), "{message}");
    }

    #[test]
    fn evdev_source_open_reports_non_device_files_as_other_error() {
        let dir = scratch_dir("open");
        fs::write(dir.join("event0"), b"not an input device").unwrap();
        let mut source = EvdevSource::new(&dir);

        let Err(regular_file) = source.open(&dir.join("event0")) else {
            panic!("a regular file is not an evdev device");
        };
        assert!(
            matches!(regular_file, OpenError::Other(_)),
            "{regular_file}"
        );
        let Err(missing) = source.open(&dir.join("event9")) else {
            panic!("a missing node cannot be opened");
        };
        assert!(matches!(missing, OpenError::Other(_)), "{missing}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_error_classification_separates_permission_denied() {
        let path = Path::new("/dev/input/event0");
        let denied = classify_open_error(path, &io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(matches!(denied, OpenError::PermissionDenied(_)), "{denied}");
        let missing = classify_open_error(path, &io::Error::from(io::ErrorKind::NotFound));
        assert!(matches!(missing, OpenError::Other(_)), "{missing}");
    }

    // ---- 実カーネル uinput テストの補助 (手順 22 / S2) ----
    //
    // 重要: 実カーネルの仮想キーボードは **キーイベントを一切 emit しない**。uinput のキーは
    // 実セッションのフォーカス窓へ届いてしまうため、「生成 → 破棄」によるホットプラグ検出の
    // 確認にだけ使う。`emit` を呼ぶコードをここへ足さないこと。
    //
    // 実 `spawn_keyboard_listener()` は利用者の実キーボードも読む。`Hotkey` (打鍵) の内容は
    // 表示も記録もしない。`expect_*` / `assert_no_event` は想定外イベントを `{other:?}` で
    // 表示するため、実デバイスを読むテストでは使わない (Block 1 監査 W2)。

    const UINPUT_PROBE_NAME: &str = "groq-whisper-e2e-kbd";

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DeviceEdge {
        Attached,
        Detached,
    }

    /// 名前が `device_name` のデバイスの `edge` を `timeout` まで待つ。それ以外のイベント
    /// (他デバイスの Attached / Detached、`ScanFailed`、`Hotkey`) は内容を見ずに読み飛ばし、
    /// 失敗メッセージには読み飛ばした件数だけを入れる (打鍵内容・他デバイス名を出さない)。
    fn wait_for_named_device_event(
        listener: &KeyboardListener,
        device_name: &str,
        edge: DeviceEdge,
        timeout: Duration,
    ) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let mut skipped = 0_usize;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match listener.receiver().recv_timeout(remaining) {
                Ok(KeyboardEvent::Attached { name, .. })
                    if edge == DeviceEdge::Attached && name == device_name =>
                {
                    return Ok(());
                }
                Ok(KeyboardEvent::Detached { name, .. })
                    if edge == DeviceEdge::Detached && name == device_name =>
                {
                    return Ok(());
                }
                Ok(_) => skipped += 1,
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "timed out after {timeout:?} waiting for {edge:?} of {device_name} \
                         (skipped {skipped} other events)"
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "listener channel closed while waiting for {edge:?} of {device_name} \
                         (skipped {skipped} other events)"
                    ));
                }
            }
        }
    }

    #[test]
    fn named_device_wait_skips_other_devices_and_hotkeys() {
        let world = FakeWorld::default();
        let other = world.connect_keyboard("event3", 100, "Other Keyboard");
        let (listener, _probes) = spawn_fake(&world);
        // 利用者の打鍵に相当するイベントが、待っているデバイスの前に届く。
        other.send(press(KeyCode::KEY_SPACE)).unwrap();
        let probe = world.connect_keyboard("event4", 101, UINPUT_PROBE_NAME);

        wait_for_named_device_event(&listener, UINPUT_PROBE_NAME, DeviceEdge::Attached, WAIT)
            .expect("the probe attach must be found among other events");

        // 送信側を閉じると reader が読み取りエラーで終わり、Detached が届く。
        drop(probe);
        wait_for_named_device_event(&listener, UINPUT_PROBE_NAME, DeviceEdge::Detached, WAIT)
            .expect("the probe detach must be found");
    }

    #[test]
    fn named_device_wait_timeout_reports_only_counts() {
        let world = FakeWorld::default();
        let other = world.connect_keyboard("event3", 100, "Other Keyboard");
        let (listener, _probes) = spawn_fake(&world);
        other.send(press(KeyCode::KEY_SPACE)).unwrap();

        let error = wait_for_named_device_event(
            &listener,
            UINPUT_PROBE_NAME,
            DeviceEdge::Attached,
            Duration::from_millis(300),
        )
        .expect_err("the probe never attaches");

        // Attached(Other Keyboard) と Hotkey の 2 件だけを数え、内容は出さない。
        assert!(
            error.contains("timed out") && error.contains("skipped 2 other events"),
            "unexpected message: {error}"
        );
        assert!(
            !error.contains("Other Keyboard") && !error.contains("Space"),
            "message must not expose other devices or keystrokes: {error}"
        );
    }

    const UINPUT_WAIT: Duration = Duration::from_secs(3);

    /// 仮想キーボード (キー能力は KEY_SPACE / KEY_A のみ) を作る。drop で消える。
    /// `emit` は呼ばない。`/dev/uinput` を開けないときは明示的に失敗する (暗黙に skip しない)。
    fn create_probe_keyboard() -> VirtualDevice {
        let keys: AttributeSet<KeyCode> =
            [KeyCode::KEY_SPACE, KeyCode::KEY_A].into_iter().collect();
        VirtualDevice::builder()
            .expect("cannot open /dev/uinput (check permissions)")
            .name(UINPUT_PROBE_NAME)
            .with_keys(&keys)
            .expect("set key capabilities")
            .build()
            .expect("create the virtual keyboard")
    }

    fn await_probe_edge(listener: &KeyboardListener, edge: DeviceEdge, started: Instant) {
        wait_for_named_device_event(listener, UINPUT_PROBE_NAME, edge, UINPUT_WAIT)
            .unwrap_or_else(|message| panic!("{message}"));
        println!(
            "[uinput] {edge:?} {UINPUT_PROBE_NAME} at +{:?}",
            started.elapsed()
        );
    }

    /// 実カーネルの uinput で、仮想キーボードの生成・破棄・再生成を実 listener が検出する (S2)。
    ///
    /// `#[ignore]` 理由: 実 `/dev/uinput` と `/dev/input` を使うため。`just e2e-hotplug` で
    /// 実行する。`verify-local` / `test-ignored` からは `--skip real_uinput` で除外する。
    #[test]
    #[ignore]
    fn real_uinput_keyboard_hotplug_is_detected() {
        let listener = spawn_keyboard_listener().expect("spawn the real keyboard listener");
        let started = Instant::now();

        let device = create_probe_keyboard();
        await_probe_edge(&listener, DeviceEdge::Attached, started);

        drop(device);
        await_probe_edge(&listener, DeviceEdge::Detached, started);

        let device = create_probe_keyboard();
        await_probe_edge(&listener, DeviceEdge::Attached, started);
        drop(device);
    }

    /// GUI の evdev 経路を目視確認する (手順 23) ための補助。仮想キーボードを
    /// 「3 秒保持 → 破棄 → 1 秒待機 → 再生成して 3 秒保持 → 破棄」する。emit しない。
    ///
    /// `#[ignore]` 理由: 実 `/dev/uinput` を使うため。`just e2e-uinput-cycle` で実行する。
    #[test]
    #[ignore]
    fn uinput_probe_device_cycle() {
        let started = Instant::now();
        for cycle in 1..=2 {
            let device = create_probe_keyboard();
            println!(
                "[uinput] cycle {cycle}: created at +{:?}",
                started.elapsed()
            );
            thread::sleep(Duration::from_secs(3));
            drop(device);
            println!(
                "[uinput] cycle {cycle}: destroyed at +{:?}",
                started.elapsed()
            );
            if cycle == 1 {
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}
