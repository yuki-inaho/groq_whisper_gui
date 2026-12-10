//! ショートカット入力の経路選択と健全性 (純粋ロジック中心)。
//!
//! 経路は 2 つ: evdev (`/dev/input` を直接読む。IME 全角時も効く) と、ウィンドウのキー入力
//! (egui)。どちらを使うかは `KeyboardHealth` が監視中のキーボード数から決め、経路が変わるたびに
//! 必ずログへ出す (暗黙の機能停止・暗黙 fallback の禁止)。
//!
//! プライバシー: 利用者の打鍵の内容はログ・stderr へ出さない (件数とデバイス名のみ)。

use crate::hotkey::{HotkeyAction, HotkeySet};
use crate::hotkey_listener::{self, KeyboardEvent, KeyboardListener, RawHotkey};
use anyhow::Result;
use eframe::egui;
use std::time::{Duration, Instant};

/// evdev の打鍵がこの時間より古いときは実行せず破棄する。ウィンドウが最小化されている間は
/// 再描画されず打鍵が溜まるため、復帰直後に古い Space/Q を誤実行しないようにする (RC-4)。
pub(super) const MAX_HOTKEY_AGE: Duration = Duration::from_millis(500);

/// 今フレームでショートカットを読む経路。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Route {
    Evdev,
    Window,
}

/// ウィンドウのキー入力を使っている理由。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WindowReason {
    /// `--disable-evdev-hotkeys` が指定された。
    DisabledByFlag,
    /// evdev を起動できなかった (理由は起動ログに出している)。
    EvdevUnavailable(String),
}

pub(super) enum ShortcutBackend {
    Evdev(KeyboardListener),
    Window(WindowReason),
}

impl ShortcutBackend {
    pub(super) fn listener(&self) -> Option<&KeyboardListener> {
        match self {
            Self::Evdev(listener) => Some(listener),
            Self::Window(_) => None,
        }
    }

    pub(super) fn window_reason(&self) -> Option<&WindowReason> {
        match self {
            Self::Evdev(_) => None,
            Self::Window(reason) => Some(reason),
        }
    }
}

/// ショートカットの入力源を決める。戻り値の 2 つ目は起動ログ。
pub(super) fn start_backend(disable_evdev: bool) -> (ShortcutBackend, Vec<String>) {
    start_backend_with(disable_evdev, hotkey_listener::spawn_keyboard_listener)
}

fn start_backend_with(
    disable_evdev: bool,
    spawn: impl FnOnce() -> Result<KeyboardListener>,
) -> (ShortcutBackend, Vec<String>) {
    if disable_evdev {
        return (
            ShortcutBackend::Window(WindowReason::DisabledByFlag),
            vec![
                "ショートカット: ウィンドウのキー入力を使用（--disable-evdev-hotkeys 指定）"
                    .to_owned(),
            ],
        );
    }

    match spawn() {
        Ok(listener) => (
            ShortcutBackend::Evdev(listener),
            vec![
                "IME 非依存ショートカット(evdev)を有効化しました。キーボードの監視状況は以降のログに表示されます。"
                    .to_owned(),
            ],
        ),
        Err(error) => {
            // anyhow の原因連鎖まで出す (`{error:#}`)。
            let detail = format!("{error:#}");
            let log = format!(
                "evdev を有効化できませんでした（{detail}）。半角入力時のみ通常ショートカットが効きます。"
            );
            (
                ShortcutBackend::Window(WindowReason::EvdevUnavailable(detail)),
                vec![log],
            )
        }
    }
}

/// 監視中のキーボード数と、それに応じた経路。I/O を持たない。
#[derive(Debug)]
pub(super) struct KeyboardHealth {
    live: usize,
    route: Route,
    /// 起動時の経路をまだログに出していない間は true。経路の遷移ログを出した時点で false。
    startup_pending: bool,
}

impl KeyboardHealth {
    /// 起動直後は 0 台・ウィンドウ経路。最初の `Attached` を処理した時点で evdev 経路へ移る。
    pub(super) fn new() -> Self {
        Self {
            live: 0,
            route: Route::Window,
            startup_pending: true,
        }
    }

    /// 起動直後に 1 回だけ、経路がウィンドウのままならそのログを返す。
    /// `apply` は経路が「変わった」ときしかログを出さないので、キーボード 0 台で始まると
    /// 何も出ず、evdev を有効化したのにウィンドウ経路で動いていることに気づけない。
    pub(super) fn report_startup(&mut self) -> Vec<String> {
        if !std::mem::take(&mut self.startup_pending) {
            return Vec::new();
        }
        match self.route {
            Route::Window => vec![route_transition_log(Route::Window, self.live)],
            // evdev へ移った時点で遷移ログを出して `startup_pending` は下りているので、ここへは来ない。
            Route::Evdev => Vec::new(),
        }
    }

    pub(super) fn route(&self) -> Route {
        self.route
    }

    pub(super) fn live(&self) -> usize {
        self.live
    }

    /// イベントを反映し、出すべきログ (イベント自体の説明 → 経路が変わったときの遷移) を返す。
    pub(super) fn apply(&mut self, event: &KeyboardEvent) -> Vec<String> {
        let described = match event {
            KeyboardEvent::Hotkey(_) => return Vec::new(),
            KeyboardEvent::Attached { name, path } => {
                self.live += 1;
                format!("キーボード監視開始: {name} ({})", path.display())
            }
            KeyboardEvent::Detached { name, path, reason } => {
                self.live = self.live.saturating_sub(1);
                format!("キーボード監視終了: {name} ({}): {reason}", path.display())
            }
            KeyboardEvent::ScanFailed { reason } => {
                format!("入力デバイスの走査に失敗: {reason}")
            }
        };

        let mut logs = vec![described];
        let route = if self.live > 0 {
            Route::Evdev
        } else {
            Route::Window
        };
        if route != self.route {
            self.route = route;
            self.startup_pending = false;
            logs.push(route_transition_log(route, self.live));
        }
        logs
    }
}

fn route_transition_log(route: Route, live: usize) -> String {
    match route {
        Route::Evdev => format!("ショートカット経路: evdev（監視 {live} 台）"),
        Route::Window => "ショートカット経路: ウィンドウのキー入力（evdev の監視キーボードが 0 台。IME 全角時は効きません。キーボードを接続済みなら `input` グループ所属を確認してください）".to_owned(),
    }
}

/// 今フレームで実行するキーと、古さで破棄した件数。
#[derive(Debug, PartialEq)]
pub(super) struct Selection {
    pub(super) dispatch: Vec<(egui::Key, egui::Modifiers)>,
    pub(super) stale_dropped: usize,
}

/// 経路ごとに、実行するキーを選ぶ。evdev 経路ではウィンドウのキーを、ウィンドウ経路では
/// evdev のキーを使わない (二重発火しない)。
pub(super) fn select_shortcuts(
    route: Route,
    focused: bool,
    now: Instant,
    evdev_keys: Vec<RawHotkey>,
    window_keys: Vec<(egui::Key, egui::Modifiers)>,
) -> Selection {
    match route {
        Route::Window => Selection {
            dispatch: window_keys,
            stale_dropped: 0,
        },
        // 他アプリでの打鍵は実行せず、ログにも数えない。
        Route::Evdev if !focused => Selection {
            dispatch: Vec::new(),
            stale_dropped: 0,
        },
        Route::Evdev => {
            let (fresh, stale): (Vec<_>, Vec<_>) = evdev_keys.into_iter().partition(|hotkey| {
                now.saturating_duration_since(hotkey.captured_at) <= MAX_HOTKEY_AGE
            });
            Selection {
                dispatch: fresh
                    .into_iter()
                    .map(|hotkey| (hotkey.key, hotkey.modifiers))
                    .collect(),
                stale_dropped: stale.len(),
            }
        }
    }
}

/// egui のイベント列から、ショートカット候補 (押下の最初の 1 回。リピートは除く) を取り出す。
pub(super) fn window_keys_from_events(events: &[egui::Event]) -> Vec<(egui::Key, egui::Modifiers)> {
    events
        .iter()
        .filter_map(|event| match event {
            egui::Event::Key {
                key,
                pressed: true,
                repeat: false,
                modifiers,
                ..
            } => Some((*key, *modifiers)),
            _ => None,
        })
        .collect()
}

/// メインパネルに出す、現在の入力経路の説明。
pub(super) fn shortcut_status_text(
    window_reason: Option<&WindowReason>,
    route: Route,
    live: usize,
) -> String {
    match (window_reason, route) {
        (Some(WindowReason::DisabledByFlag), _) => {
            "入力: ウィンドウ（--disable-evdev-hotkeys）".to_owned()
        }
        (Some(WindowReason::EvdevUnavailable(_)), _) => {
            "入力: ウィンドウ（evdev 利用不可）".to_owned()
        }
        (None, Route::Evdev) => format!("入力: evdev {live} 台"),
        (None, Route::Window) => format!("入力: ウィンドウ（evdev {live} 台）"),
    }
}

/// ショートカットとして処理するキーの分類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShortcutAction {
    /// 終了キー (Esc / Q)。修飾キーに関係なく、ホットキーの設定とも独立。
    Quit,
    /// 割り当て済みのホットキー。
    Hotkey(HotkeyAction),
}

/// キーを分類する。描画前の `reserve_shortcut_keys` と実行側の `dispatch_shortcut` が
/// 同じこの関数を使うので、「ウィジェットへ渡さないキー」と「実行するキー」は常に一致する。
pub(super) fn classify_shortcut(
    hotkeys: &HotkeySet,
    key: egui::Key,
    modifiers: egui::Modifiers,
) -> Option<ShortcutAction> {
    if is_quit_key(key) {
        return Some(ShortcutAction::Quit);
    }
    hotkeys.trigger(key, modifiers).map(ShortcutAction::Hotkey)
}

/// ショートカットのキー押下を egui のウィジェットへ渡さない (RC-3)。
///
/// egui はフォーカス中のボタンへ Space/Enter の押下を「クリック」として渡す。Space を録音の
/// ホットキーにしていると、ホットキーの実行とボタンのクリックが同じ 1 回の押下で二重に起きる。
/// ショートカットの読み取りの後・描画の前に呼び、該当する押下イベント (リピート含む) を
/// 取り除く。離したイベントとテキスト入力は残す (テキスト欄への入力を妨げない)。
pub(super) fn reserve_shortcut_keys(ctx: &egui::Context, hotkeys: &HotkeySet) {
    ctx.input_mut(|input| {
        input.events.retain(|event| {
            !matches!(
                event,
                egui::Event::Key { key, pressed: true, modifiers, .. }
                    if classify_shortcut(hotkeys, *key, *modifiers).is_some()
            )
        });
    });
}

/// 終了キー (Esc / Q)。ホットキーの設定にかかわらず常に有効。
fn is_quit_key(key: egui::Key) -> bool {
    matches!(key, egui::Key::Escape | egui::Key::Q)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use egui::{Key, Modifiers};
    use std::path::PathBuf;

    fn attached(name: &str, event: &str) -> KeyboardEvent {
        KeyboardEvent::Attached {
            name: name.to_owned(),
            path: PathBuf::from(format!("/dev/input/{event}")),
        }
    }

    fn detached(name: &str, event: &str, reason: &str) -> KeyboardEvent {
        KeyboardEvent::Detached {
            name: name.to_owned(),
            path: PathBuf::from(format!("/dev/input/{event}")),
            reason: reason.to_owned(),
        }
    }

    fn raw_hotkey(key: Key, captured_at: Instant) -> RawHotkey {
        RawHotkey {
            key,
            modifiers: Modifiers::default(),
            captured_at,
        }
    }

    // ---- KeyboardHealth ----

    #[test]
    fn health_starts_on_window_route_without_keyboards() {
        let health = KeyboardHealth::new();
        assert_eq!(health.route(), Route::Window);
        assert_eq!(health.live(), 0);
    }

    #[test]
    fn health_switches_to_evdev_on_first_attach() {
        let mut health = KeyboardHealth::new();
        let logs = health.apply(&attached("Kbd", "event3"));
        assert_eq!(
            logs,
            vec![
                "キーボード監視開始: Kbd (/dev/input/event3)".to_owned(),
                "ショートカット経路: evdev（監視 1 台）".to_owned(),
            ]
        );
        assert_eq!(health.route(), Route::Evdev);
        assert_eq!(health.live(), 1);
    }

    #[test]
    fn health_returns_to_window_when_last_keyboard_detaches() {
        let mut health = KeyboardHealth::new();
        health.apply(&attached("Kbd", "event3"));
        let logs = health.apply(&detached("Kbd", "event3", "device removed"));
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert_eq!(
            logs[0],
            "キーボード監視終了: Kbd (/dev/input/event3): device removed"
        );
        assert!(logs[1].starts_with("ショートカット経路: ウィンドウのキー入力"));
        assert!(logs[1].contains("0 台"), "{}", logs[1]);
        assert!(logs[1].contains("IME 全角時は効きません"), "{}", logs[1]);
        assert!(logs[1].contains("`input` グループ"), "{}", logs[1]);
        assert_eq!(health.route(), Route::Window);
        assert_eq!(health.live(), 0);
    }

    #[test]
    fn health_stays_evdev_while_other_keyboard_remains() {
        let mut health = KeyboardHealth::new();
        health.apply(&attached("A", "event3"));
        let second = health.apply(&attached("B", "event4"));
        assert_eq!(
            second,
            vec!["キーボード監視開始: B (/dev/input/event4)".to_owned()]
        );
        let after_detach = health.apply(&detached("A", "event3", "gone"));
        assert_eq!(after_detach.len(), 1, "no route change: {after_detach:?}");
        assert_eq!(health.route(), Route::Evdev);
        assert_eq!(health.live(), 1);
    }

    #[test]
    fn health_does_not_underflow_on_unknown_detach() {
        let mut health = KeyboardHealth::new();
        let logs = health.apply(&detached("Ghost", "event9", "gone"));
        assert_eq!(logs.len(), 1, "no route change: {logs:?}");
        assert_eq!(health.live(), 0);
        assert_eq!(health.route(), Route::Window);
    }

    #[test]
    fn health_logs_scan_failure() {
        let mut health = KeyboardHealth::new();
        health.apply(&attached("Kbd", "event3"));
        let logs = health.apply(&KeyboardEvent::ScanFailed {
            reason: "boom".to_owned(),
        });
        assert_eq!(logs, vec!["入力デバイスの走査に失敗: boom".to_owned()]);
        assert_eq!(
            health.route(),
            Route::Evdev,
            "a scan failure alone keeps the route"
        );
    }

    #[test]
    fn health_ignores_hotkey_events() {
        let mut health = KeyboardHealth::new();
        let hotkey = raw_hotkey(Key::Space, Instant::now());
        assert!(health.apply(&KeyboardEvent::Hotkey(hotkey)).is_empty());
        assert_eq!(health.live(), 0);
    }

    // ---- 起動時の経路ログ (Block 2 監査 W1) ----

    #[test]
    fn startup_with_zero_keyboards_logs_window_route_once() {
        let mut health = KeyboardHealth::new();
        // 初回フレームでキューのイベントを反映した後 (0 台なのでイベントなし)。
        let first = health.report_startup();
        assert_eq!(
            first,
            vec![route_transition_log(Route::Window, 0)],
            "the window route must be reported at startup"
        );
        assert!(first[0].contains("`input` グループ"), "{}", first[0]);
        // 以降のフレームでは繰り返さない。
        assert!(health.report_startup().is_empty());
        assert_eq!(health.route(), Route::Window);
    }

    #[test]
    fn startup_with_keyboards_logs_evdev_route() {
        let mut health = KeyboardHealth::new();
        let applied = health.apply(&attached("Kbd", "event3"));
        assert_eq!(applied.len(), 2, "attach + evdev transition: {applied:?}");
        assert_eq!(applied[1], "ショートカット経路: evdev（監視 1 台）");
        // 遷移ログを出し済みなので、ウィンドウ経路のログは出さない。
        assert!(health.report_startup().is_empty());
        assert_eq!(health.route(), Route::Evdev);
    }

    #[test]
    fn startup_does_not_repeat_window_log_after_a_transition() {
        let mut health = KeyboardHealth::new();
        // 初回フレームに「接続→切断」が入っていた場合: 遷移ログ (evdev→ウィンドウ) が既に出ている。
        health.apply(&attached("Kbd", "event3"));
        health.apply(&detached("Kbd", "event3", "gone"));
        assert_eq!(health.route(), Route::Window);
        assert!(
            health.report_startup().is_empty(),
            "no duplicate window log"
        );
    }

    // ---- select_shortcuts ----

    #[test]
    fn select_dispatches_fresh_evdev_keys_when_focused() {
        let now = Instant::now();
        let selection = select_shortcuts(
            Route::Evdev,
            true,
            now,
            vec![raw_hotkey(Key::Space, now - Duration::from_millis(10))],
            vec![],
        );
        assert_eq!(
            selection,
            Selection {
                dispatch: vec![(Key::Space, Modifiers::default())],
                stale_dropped: 0,
            }
        );
    }

    #[test]
    fn select_drops_evdev_keys_when_unfocused() {
        let now = Instant::now();
        let selection = select_shortcuts(
            Route::Evdev,
            false,
            now,
            vec![raw_hotkey(Key::Space, now)],
            vec![],
        );
        // 他アプリでの打鍵: 実行せず、古さの件数にも数えない (ログも出さない)。
        assert_eq!(
            selection,
            Selection {
                dispatch: vec![],
                stale_dropped: 0,
            }
        );
    }

    #[test]
    fn select_drops_and_counts_stale_evdev_keys() {
        let now = Instant::now();
        let selection = select_shortcuts(
            Route::Evdev,
            true,
            now,
            vec![
                raw_hotkey(Key::Space, now - MAX_HOTKEY_AGE - Duration::from_millis(1)),
                raw_hotkey(Key::Q, now - MAX_HOTKEY_AGE),
            ],
            vec![],
        );
        // ちょうど MAX_HOTKEY_AGE は有効、それを超えたものだけを古いとして破棄する。
        assert_eq!(
            selection,
            Selection {
                dispatch: vec![(Key::Q, Modifiers::default())],
                stale_dropped: 1,
            }
        );
    }

    #[test]
    fn select_uses_only_window_keys_on_window_route() {
        let now = Instant::now();
        let window_keys = vec![(Key::Space, Modifiers::default())];
        for focused in [true, false] {
            let selection = select_shortcuts(
                Route::Window,
                focused,
                now,
                vec![raw_hotkey(Key::Q, now)],
                window_keys.clone(),
            );
            assert_eq!(
                selection,
                Selection {
                    dispatch: window_keys.clone(),
                    stale_dropped: 0,
                },
                "focused={focused}"
            );
        }
    }

    #[test]
    fn select_ignores_window_keys_on_evdev_route() {
        let now = Instant::now();
        let selection = select_shortcuts(
            Route::Evdev,
            true,
            now,
            vec![raw_hotkey(Key::Space, now)],
            vec![(Key::Space, Modifiers::default())],
        );
        // 同じ打鍵が evdev とウィンドウの両方から届いても、1 回しか実行しない。
        assert_eq!(selection.dispatch, vec![(Key::Space, Modifiers::default())]);
    }

    #[test]
    fn window_keys_ignore_repeats_and_releases() {
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::default()
        };
        let key_event = |key, pressed, repeat, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        };
        let events = vec![
            key_event(Key::Space, true, false, Modifiers::default()),
            key_event(Key::Space, true, true, Modifiers::default()),
            key_event(Key::Space, false, false, Modifiers::default()),
            egui::Event::Text("a".to_owned()),
            key_event(Key::S, true, false, ctrl),
        ];
        assert_eq!(
            window_keys_from_events(&events),
            vec![(Key::Space, Modifiers::default()), (Key::S, ctrl)]
        );
    }

    // ---- shortcut_status_text ----

    #[test]
    fn status_text_shows_evdev_count() {
        assert_eq!(
            shortcut_status_text(None, Route::Evdev, 3),
            "入力: evdev 3 台"
        );
    }

    #[test]
    fn status_text_shows_window_reasons() {
        assert_eq!(
            shortcut_status_text(None, Route::Window, 0),
            "入力: ウィンドウ（evdev 0 台）"
        );
        assert_eq!(
            shortcut_status_text(Some(&WindowReason::DisabledByFlag), Route::Window, 0),
            "入力: ウィンドウ（--disable-evdev-hotkeys）"
        );
        assert_eq!(
            shortcut_status_text(
                Some(&WindowReason::EvdevUnavailable("denied".to_owned())),
                Route::Window,
                0
            ),
            "入力: ウィンドウ（evdev 利用不可）"
        );
    }

    #[test]
    fn quit_keys_are_escape_and_q() {
        assert!(is_quit_key(egui::Key::Escape));
        assert!(is_quit_key(egui::Key::Q));
        assert!(!is_quit_key(egui::Key::Space));
    }

    // ---- classify_shortcut (Block 2 監査 N1) ----

    #[test]
    fn classify_quit_keys_regardless_of_modifiers() {
        let hotkeys = plain_space_toggle();
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::default()
        };
        assert_eq!(
            classify_shortcut(&hotkeys, Key::Escape, Modifiers::default()),
            Some(ShortcutAction::Quit)
        );
        assert_eq!(
            classify_shortcut(&hotkeys, Key::Q, ctrl),
            Some(ShortcutAction::Quit)
        );
    }

    #[test]
    fn classify_maps_bound_keys_to_their_hotkey_action() {
        let toggle = plain_space_toggle();
        assert_eq!(
            classify_shortcut(&toggle, Key::Space, Modifiers::default()),
            Some(ShortcutAction::Hotkey(HotkeyAction::Toggle))
        );

        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Modifiers::default()
        };
        let split = HotkeySet::from_strings(None, Some("Ctrl+S"), Some("Ctrl+E")).expect("hotkeys");
        assert_eq!(
            classify_shortcut(&split, Key::S, ctrl),
            Some(ShortcutAction::Hotkey(HotkeyAction::Start))
        );
        assert_eq!(
            classify_shortcut(&split, Key::E, ctrl),
            Some(ShortcutAction::Hotkey(HotkeyAction::Stop))
        );
    }

    #[test]
    fn classify_ignores_unbound_keys_and_mismatched_modifiers() {
        let hotkeys = plain_space_toggle();
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(
            classify_shortcut(&hotkeys, Key::Enter, Modifiers::default()),
            None
        );
        assert_eq!(classify_shortcut(&hotkeys, Key::Space, shift), None);
    }

    // ---- reserve_shortcut_keys (headless egui) ----

    fn key_event(key: Key, pressed: bool, repeat: bool, modifiers: Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat,
            modifiers,
        }
    }

    fn plain_space_toggle() -> HotkeySet {
        HotkeySet::from_strings(None, None, None).expect("default hotkeys")
    }

    /// 1 フレーム目でボタンへフォーカスを移し、2 フレーム目に `events` を投入する。
    /// 戻り値は (フォーカス中ボタンがクリックされたか, 描画時点で残っていたイベント)。
    fn run_with_focused_button(
        events: Vec<egui::Event>,
        reserve: Option<&HotkeySet>,
    ) -> (bool, Vec<egui::Event>) {
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| ui.button("録音開始").request_focus());
        });

        let mut clicked = false;
        let mut remaining = Vec::new();
        let input = egui::RawInput {
            events,
            ..egui::RawInput::default()
        };
        let _ = ctx.run(input, |ctx| {
            if let Some(hotkeys) = reserve {
                reserve_shortcut_keys(ctx, hotkeys);
            }
            remaining = ctx.input(|input| input.events.clone());
            egui::CentralPanel::default().show(ctx, |ui| {
                clicked = ui.button("録音開始").clicked();
            });
        });
        (clicked, remaining)
    }

    #[test]
    fn reserved_space_does_not_click_focused_button() {
        let space = || vec![key_event(Key::Space, true, false, Modifiers::default())];
        // 前提: 予約しなければ egui はフォーカス中ボタンを Space でクリックする。
        assert!(run_with_focused_button(space(), None).0);
        // Space がホットキーなら、ウィジェットへ渡さない。
        assert!(!run_with_focused_button(space(), Some(&plain_space_toggle())).0);
    }

    #[test]
    fn reserved_repeat_event_is_also_removed() {
        let repeat = || vec![key_event(Key::Space, true, true, Modifiers::default())];
        assert!(run_with_focused_button(repeat(), None).0);
        assert!(!run_with_focused_button(repeat(), Some(&plain_space_toggle())).0);
    }

    #[test]
    fn unreserved_key_still_reaches_focused_button() {
        // Enter はホットキーでも終了キーでもないので、通常どおりボタンを押せる。
        let enter = vec![key_event(Key::Enter, true, false, Modifiers::default())];
        assert!(run_with_focused_button(enter, Some(&plain_space_toggle())).0);
    }

    #[test]
    fn modified_space_is_not_reserved_when_binding_is_plain_space() {
        // ディスパッチと同一の判定: Shift+Space は Space のトグルと一致しないので予約しない。
        let shift = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        let shift_space = vec![key_event(Key::Space, true, false, shift)];
        assert!(run_with_focused_button(shift_space, Some(&plain_space_toggle())).0);
    }

    #[test]
    fn reserve_keeps_releases_text_and_other_keys() {
        let events = vec![
            key_event(Key::Space, true, false, Modifiers::default()),
            key_event(Key::Space, false, false, Modifiers::default()),
            key_event(Key::Q, true, false, Modifiers::default()),
            key_event(Key::A, true, false, Modifiers::default()),
            egui::Event::Text(" ".to_owned()),
        ];
        let (_, remaining) = run_with_focused_button(events, Some(&plain_space_toggle()));
        // 押下の Space と終了キー Q だけが除かれ、離したイベント・他のキー・テキストは残る。
        assert!(
            matches!(
                remaining.as_slice(),
                [
                    egui::Event::Key { key: Key::Space, pressed: false, .. },
                    egui::Event::Key { key: Key::A, pressed: true, .. },
                    egui::Event::Text(text),
                ] if text == " "
            ),
            "{remaining:?}"
        );
    }

    // ---- start_backend ----

    #[test]
    fn start_backend_with_flag_does_not_spawn_listener() {
        let (backend, logs) =
            start_backend_with(true, || panic!("the listener must not be spawned"));
        assert_eq!(backend.window_reason(), Some(&WindowReason::DisabledByFlag));
        assert!(backend.listener().is_none());
        assert_eq!(
            logs,
            vec![
                "ショートカット: ウィンドウのキー入力を使用（--disable-evdev-hotkeys 指定）"
                    .to_owned()
            ]
        );
    }

    #[test]
    fn start_backend_reports_unavailable_with_full_error_chain() {
        let (backend, logs) = start_backend_with(false, || {
            Err(anyhow!("permission denied on all nodes")
                .context("failed to scan the input devices"))
        });
        let Some(WindowReason::EvdevUnavailable(detail)) = backend.window_reason() else {
            panic!("expected EvdevUnavailable");
        };
        // anyhow の原因連鎖まで含める (`{error:#}`)。
        assert!(
            detail.contains("failed to scan the input devices: permission denied on all nodes"),
            "{detail}"
        );
        assert_eq!(logs.len(), 1);
        assert!(
            logs[0].contains("failed to scan the input devices: permission denied on all nodes"),
            "{}",
            logs[0]
        );
        assert!(
            logs[0].contains("半角入力時のみ通常ショートカットが効きます"),
            "{}",
            logs[0]
        );
    }
}
