use crate::audio::{self, AudioCaptureRequest, InputDeviceInfo, RecordingSession};
use crate::config::AppConfig;
use crate::copy_guard::{CopyGuard, CopyRequestDecision, SuccessCopy};
use crate::hotkey::HotkeyAction;
use crate::hotkey_listener::KeyboardEvent;
use crate::persistence::{self, LastResultRecord, StoredAppState};
use crate::transcriber;
use crate::usage::{self, SessionUsage};
use arboard::Clipboard;
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

mod job;
mod log;
mod panels;
mod shortcuts;
mod view;

use job::{
    apply_job_aborted, can_start_recording, run_transcription_worker, CompletedJob, InFlightJobs,
};
use log::LogBuffer;
use shortcuts::{
    classify_shortcut, reserve_shortcut_keys, select_shortcuts, window_keys_from_events,
    KeyboardHealth, ShortcutAction, ShortcutBackend,
};
use view::{advance_result_index, compact_status_message, format_duration};

/// 手動コピー成功時に、状態表示とログの両方へ出す文言。
const COPIED_LAST_TRANSCRIPT_MESSAGE: &str = "直前の文字起こしをクリップボードへコピーしました。";
/// 録音停止直後に、状態表示と `Stage` メッセージの両方へ出す文言。
const FINALIZING_RECORDING_MESSAGE: &str = "録音停止。音声ファイルを確定しています。";

pub struct VoiceDeskApp {
    config: AppConfig,
    persisted: StoredAppState,
    devices: Vec<InputDeviceInfo>,
    selected_device: Option<String>,
    recorder: Option<RecordingSession>,
    smoothed_level: f32,
    result_index: Option<u64>,
    status: UiStatus,
    transcript_text: String,
    copy_guard: CopyGuard,
    /// 実行中の転写ジョブ（録音確定〜JobFinished）。コピー保留の「転写中」判定に使う。
    in_flight_jobs: InFlightJobs,
    logs: LogBuffer,
    show_settings: bool,
    session_usage: SessionUsage,
    show_exit_summary: bool,
    exit_confirmed: bool,
    shortcut_backend: ShortcutBackend,
    keyboard_health: KeyboardHealth,
    tx: Sender<AppMessage>,
    rx: Receiver<AppMessage>,
}

#[derive(Debug, Clone)]
enum UiStatus {
    Idle,
    Recording,
    Processing(String),
    Success(String),
    Error(String),
}

/// 設定画面から変更できる項目。永続化はこの単位で行い、CLI や環境変数による
/// 一時的な上書きを `state.json` へ漏らさない。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PreferenceField {
    UiMode,
    InputDevice,
    Model,
    GpuOffload,
}

#[derive(Debug)]
enum AppMessage {
    Stage(String),
    Log(String),
    // `CompletedJob` は `CompletedRecording` + `TranscriptionResult` を保持し
    // 250 バイト程度あるため、`Stage(String)` (~24 バイト) との variant サイズ差
    // を抑える目的で `Box` で間接参照する (clippy::large_enum_variant 対策)。
    JobFinished(Result<Box<CompletedJob>, String>),
    /// 転写ワーカーが `JobFinished` を送らずに終了した（panic 等）。
    /// 実行中ジョブ・コピー予約を片付け、画面を Error にして録音を再開できるようにする
    /// (`apply_job_aborted`)。
    JobAborted,
}

impl VoiceDeskApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        config: AppConfig,
        persisted: StoredAppState,
    ) -> Self {
        let ui_font = crate::ui::configure(&cc.egui_ctx);
        let InitialDevices {
            devices,
            listing_error,
        } = initial_devices(audio::list_input_devices());
        let selected_device = resolve_initial_device(&config, &persisted, &devices);
        let (tx, rx) = unbounded();
        let (shortcut_backend, shortcut_logs) =
            shortcuts::start_backend(config.disable_evdev_hotkeys);

        let mut app = Self {
            config,
            persisted,
            devices,
            selected_device,
            recorder: None,
            smoothed_level: 0.0,
            result_index: None,
            status: UiStatus::Idle,
            transcript_text: String::new(),
            copy_guard: CopyGuard::default(),
            in_flight_jobs: InFlightJobs::default(),
            logs: LogBuffer::default(),
            show_settings: false,
            session_usage: SessionUsage::default(),
            show_exit_summary: false,
            exit_confirmed: false,
            shortcut_backend,
            keyboard_health: KeyboardHealth::new(),
            tx,
            rx,
        };

        app.show_settings = app.config.show_settings_on_launch;
        app.append_log("UI テーマ: light");
        match ui_font {
            Some(path) => app.append_log(format!("UI フォント: {}", path.display())),
            None => app.append_log(
                "日本語 UI フォントを自動検出できませんでした。システムの既定フォントを使います。",
            ),
        }
        app.append_log(format!(
            "ショートカット: {}",
            app.config.hotkeys.description()
        ));

        app.append_log(initial_device_log(
            listing_error.as_deref(),
            app.selected_device.as_deref(),
        ));

        if app.config.api_key.is_none() {
            app.append_log(
                "GROQ_API_KEY が未設定です。録音はできますが、転写 API 呼び出しは失敗します。",
            );
        }

        if let Some(last_result) = &app.persisted.last_result {
            app.append_log(format!("前回転写: {}", last_result.occurred_at_local));
        }

        // 入力源の選択結果 (evdev / ウィンドウ) を必ずログへ出す (暗黙 fallback 禁止)。
        for line in shortcut_logs {
            app.log_shortcut(line);
        }

        app
    }

    fn process_messages(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            match message {
                AppMessage::Stage(stage) => {
                    self.status = UiStatus::Processing(stage.clone());
                    self.append_log(stage);
                }
                AppMessage::Log(message) => {
                    self.append_log(message);
                }
                AppMessage::JobFinished(result) => {
                    // Ok / Err のどちらも転写ジョブの終了。
                    self.in_flight_jobs.finish();
                    match result {
                        Ok(job) => self.handle_completed_job(*job),
                        Err(error) => {
                            self.status = UiStatus::Error(error.clone());
                            self.append_log(format!("エラー: {error}"));
                            if self.copy_guard.resolve_failure() {
                                self.append_log(
                                    "転写に失敗したため、予約していたコピーを取り消しました（前回の結果はコピーしません）。",
                                );
                            }
                        }
                    }
                }
                AppMessage::JobAborted => {
                    let effects = apply_job_aborted(&mut self.in_flight_jobs, &mut self.copy_guard);
                    self.status = effects.status;
                    for line in effects.logs {
                        self.append_log(line);
                    }
                }
            }
        }
    }

    fn handle_completed_job(&mut self, job: CompletedJob) {
        let request_id = job.transcript.request_id.clone();
        let elapsed_ms = job.transcript.elapsed.as_millis();
        let recording_duration = job.recording.duration;
        let model = job.model.clone();
        self.transcript_text = job.transcript.text.clone();
        // 成功した CompletedJob だけがここへ到達する。転写失敗や手動コピーでは進めない。
        self.result_index = Some(advance_result_index(self.result_index));

        let success_copy = self
            .copy_guard
            .resolve_success(self.config.copy_to_clipboard);
        if success_copy == SuccessCopy::Reserved {
            self.append_log("予約していたコピーを新しい転写結果で実行します。");
        }
        let copied_to_clipboard =
            success_copy.should_copy() && self.copy_text_to_clipboard(&job.transcript.text);

        let audio_path = if self.config.keep_audio {
            Some(job.recording.encoded_audio.path.clone())
        } else {
            None
        };

        let char_count = job.transcript.text.chars().count();
        let preview: String = job.transcript.text.chars().take(120).collect();
        apply_last_result(
            &mut self.persisted,
            LastResultRecord::now(
                preview,
                char_count,
                model.clone(),
                request_id.clone(),
                copied_to_clipboard,
                audio_path,
            ),
        );
        self.session_usage
            .record_transcription(&model, recording_duration);

        self.save_persisted_or_log();

        let status_message = match request_id.as_deref() {
            Some(request_id) => format!(
                "文字起こし完了。{} 文字。{} ms。request_id={request_id}",
                char_count, elapsed_ms
            ),
            None => format!("文字起こし完了。{} 文字。{} ms。", char_count, elapsed_ms),
        };

        self.status = UiStatus::Success(status_message.clone());
        self.append_log(status_message);
        self.append_log(format!(
            "今回の推定利用: {} request / 実音声 {} / 課金対象 {} / 推定 {}",
            self.session_usage.total_requests(),
            usage::format_seconds(self.session_usage.total_actual_seconds()),
            usage::format_seconds(self.session_usage.total_billable_seconds()),
            usage::format_usd(self.session_usage.estimated_total_cost_usd()),
        ));

        if let Some(raw_response) = job.transcript.raw_response {
            self.append_log("Groq 応答 JSON をデバッグログに保持しました。");
            self.append_log(raw_response);
        }
    }

    /// 与えられたテキストをクリップボードへ書き込む。成功可否を返し、失敗時は
    /// 理由をデバッグログへ残す。自動コピー(転写完了時)と手動コピー(ボタン)で共用する。
    fn copy_text_to_clipboard(&mut self, text: &str) -> bool {
        match Clipboard::new() {
            Ok(mut clipboard) => match clipboard.set_text(text.to_owned()) {
                Ok(_) => true,
                Err(error) => {
                    self.append_log(format!("クリップボード更新失敗: {error}"));
                    false
                }
            },
            Err(error) => {
                self.append_log(format!("クリップボード初期化失敗: {error}"));
                false
            }
        }
    }

    /// 「クリップボードへコピー」ボタンの押下を処理する。転写中のコピーを保留するかは
    /// `CopyGuard` が判定する。保留時は前回の結果をコピーせず、状態表示も変えない。
    fn request_manual_copy(&mut self) {
        match self
            .copy_guard
            .request_copy(self.in_flight_jobs.is_active())
        {
            CopyRequestDecision::CopyNow => {
                let text = self.transcript_text.clone();
                if self.copy_text_to_clipboard(&text) {
                    self.status = UiStatus::Success(COPIED_LAST_TRANSCRIPT_MESSAGE.to_string());
                    self.append_log(COPIED_LAST_TRANSCRIPT_MESSAGE);
                }
            }
            CopyRequestDecision::Defer => {
                self.append_log(
                    "転写中のためコピーを予約しました。完了後に新しい結果をコピーします。",
                );
            }
        }
    }

    /// 「転写中のコピーは完了まで保留」トグルを変更する。状態は永続化しない。
    /// OFF にして予約を取り消した場合は、旧結果へ fallback しないことをログへ明示する。
    fn set_copy_guard_enabled(&mut self, enabled: bool) {
        let cancelled_pending = self.copy_guard.set_enabled(enabled);
        self.append_log(format!(
            "転写中のコピー保留: {}",
            if enabled { "ON" } else { "OFF" }
        ));
        if cancelled_pending {
            self.append_log(
                "トグル OFF により予約していたコピーを取り消しました（前回の結果はコピーしません）。",
            );
        }
    }

    fn refresh_devices(&mut self) {
        match audio::list_input_devices() {
            Ok(devices) => {
                self.devices = devices;

                let current_is_valid = self.selected_device.as_ref().is_some_and(|selected| {
                    self.devices.iter().any(|device| &device.name == selected)
                });

                if !current_is_valid {
                    self.selected_device = self
                        .devices
                        .iter()
                        .find(|device| device.is_default)
                        .or_else(|| self.devices.first())
                        .map(|device| device.name.clone());
                }

                self.append_log("入力デバイス一覧を更新しました。");
            }
            Err(error) => {
                self.status = UiStatus::Error(error.to_string());
                self.append_log(format!("入力デバイス更新失敗: {error}"));
            }
        }
    }

    /// `self.persisted` を保存する。失敗しても動作は続けるが、必ずログへ残す
    /// (暗黙に握りつぶさない)。`persisted` へは、転写結果・設定画面でユーザーが実際に変更した
    /// 項目・設定画面の表示状態だけを反映するので、CLI / 環境変数による実行時上書きは保存されない。
    fn save_persisted_or_log(&mut self) {
        if let Err(error) = persistence::save_state(&self.persisted) {
            self.append_log(format!("設定保存失敗: {error}"));
        }
    }

    /// 設定画面でユーザーが実際に変更した項目だけを保存する。
    fn persist_preferences(&mut self, changed: &BTreeSet<PreferenceField>) {
        apply_preference_changes(
            &mut self.persisted,
            &self.config,
            self.selected_device.as_deref(),
            changed,
        );
        self.save_persisted_or_log();
    }

    /// ユーザー操作で設定画面の表示状態が変わった時だけ保存する。
    /// 起動時の `--show-settings` は実行時上書きであり、永続値へは反映しない。
    fn set_show_settings(&mut self, show: bool) {
        if self.show_settings == show {
            return;
        }

        self.show_settings = show;
        self.persisted.show_settings = show;
        self.save_persisted_or_log();
    }

    fn append_log(&mut self, message: impl Into<String>) {
        self.logs.push(&message.into());
    }

    fn start_recording(&mut self) {
        if let Err(reason) = can_start_recording(self.recorder.is_some(), &self.in_flight_jobs) {
            self.append_log(reason);
            return;
        }

        let request = AudioCaptureRequest {
            preferred_device_name: self.selected_device.clone(),
            encoder_settings: self.config.encoder_settings(),
        };

        match audio::start_recording(request) {
            Ok(session) => {
                self.append_log("録音を開始しました。");
                self.recorder = Some(session);
                self.status = UiStatus::Recording;
            }
            Err(error) => {
                self.status = UiStatus::Error(error.to_string());
                self.append_log(format!("録音開始失敗: {error}"));
            }
        }
    }

    fn stop_recording(&mut self) {
        let Some(session) = self.recorder.take() else {
            return;
        };

        let tx = self.tx.clone();
        let transcriber_config = self.config.transcriber_config();
        let keep_audio = self.config.keep_audio;

        self.in_flight_jobs.start();
        self.status = UiStatus::Processing(FINALIZING_RECORDING_MESSAGE.to_string());

        // `RecordingSession` holds a `cpal::Stream`, which is `!Send` on ALSA/
        // JACK backends. Finalize the recording on the current (UI) thread so
        // only the `Send`-safe `CompletedRecording` crosses the thread boundary.
        let _ = tx.send(AppMessage::Stage(FINALIZING_RECORDING_MESSAGE.to_string()));
        let recording = match session.stop() {
            Ok(recording) => recording,
            Err(error) => {
                let _ = tx.send(AppMessage::JobFinished(Err(error.to_string())));
                return;
            }
        };

        std::thread::spawn(move || {
            run_transcription_worker(
                recording,
                transcriber_config,
                keep_audio,
                transcriber::transcribe_file,
                tx,
            );
        });
    }

    fn toggle_recording(&mut self) {
        if self.recorder.is_some() {
            self.stop_recording();
        } else {
            self.start_recording();
        }
    }

    /// ショートカットの診断を app ログと stderr へ出す。デバイス名・件数・理由だけを扱い、
    /// 利用者の打鍵の内容は出さない。
    fn log_shortcut(&mut self, message: String) {
        eprintln!("[groq-whisper-app] hotkey: {message}");
        self.append_log(message);
    }

    /// evdev リスナーのイベントを反映し、今フレームの経路 (evdev / ウィンドウ) で実行する
    /// キーを選んで振り分ける。経路はフレームごとにどちらか一方だけなので二重発火しない。
    fn process_hotkeys(&mut self, ctx: &egui::Context) {
        let evdev_active = self.shortcut_backend.listener().is_some();
        let events: Vec<KeyboardEvent> = match self.shortcut_backend.listener() {
            Some(listener) => listener.receiver().try_iter().collect(),
            None => Vec::new(),
        };

        let mut evdev_keys = Vec::new();
        for event in events {
            if let KeyboardEvent::Hotkey(hotkey) = &event {
                evdev_keys.push(*hotkey);
            }
            for line in self.keyboard_health.apply(&event) {
                self.log_shortcut(line);
            }
        }
        // 起動時に監視キーボードが 0 台だとイベントが 1 件も来ず、経路の遷移ログも出ない。
        // evdev を有効化したのにウィンドウ経路で動いていることを、最初のフレームで 1 回だけ出す。
        // (フラグ指定・evdev 利用不可の場合は起動ログで理由を出し済みなので対象外)
        if evdev_active {
            for line in self.keyboard_health.report_startup() {
                self.log_shortcut(line);
            }
        }

        let window_keys = window_keys_from_events(&ctx.input(|input| input.events.clone()));
        let focused = ctx.input(|input| input.focused);
        let selection = select_shortcuts(
            self.keyboard_health.route(),
            focused,
            Instant::now(),
            evdev_keys,
            window_keys,
        );

        if selection.stale_dropped > 0 {
            self.log_shortcut(format!(
                "最小化中などに溜まった古いキー入力 {} 件を破棄しました。",
                selection.stale_dropped
            ));
        }
        for (key, modifiers) in selection.dispatch {
            if self.dispatch_shortcut(ctx, key, modifiers) {
                break;
            }
        }
    }

    /// 論理キー + 修飾キーをショートカット動作へ振り分ける。evdev 経路とウィンドウ経路で
    /// 共通利用する (DRY)。同フレームの後続キーを見ない場合に true を返す。
    fn dispatch_shortcut(
        &mut self,
        ctx: &egui::Context,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) -> bool {
        match classify_shortcut(&self.config.hotkeys, key, modifiers) {
            Some(ShortcutAction::Quit) => {
                self.request_exit(ctx);
                true
            }
            Some(ShortcutAction::Hotkey(HotkeyAction::Toggle)) => {
                self.toggle_recording();
                true
            }
            Some(ShortcutAction::Hotkey(HotkeyAction::Start)) => {
                if self.recorder.is_none() {
                    self.start_recording();
                }
                true
            }
            Some(ShortcutAction::Hotkey(HotkeyAction::Stop)) => {
                if self.recorder.is_some() {
                    self.stop_recording();
                }
                true
            }
            None => false,
        }
    }

    fn request_exit(&mut self, ctx: &egui::Context) {
        if self.show_exit_summary {
            self.confirm_exit(ctx);
        } else {
            self.show_exit_summary = true;
        }
    }

    fn confirm_exit(&mut self, ctx: &egui::Context) {
        self.exit_confirmed = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        let close_requested = ctx.input(|input| input.viewport().close_requested());
        if close_requested && !self.exit_confirmed {
            if self.show_exit_summary {
                self.confirm_exit(ctx);
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.show_exit_summary = true;
            }
        }
    }

    fn status_text(&self) -> String {
        match &self.status {
            UiStatus::Idle => "待機中".to_string(),
            UiStatus::Recording => {
                let elapsed = self
                    .recorder
                    .as_ref()
                    .map(|recorder| recorder.elapsed())
                    .unwrap_or_else(|| Duration::from_secs(0));
                format!("録音中 {}", format_duration(elapsed))
            }
            UiStatus::Processing(message) => compact_status_message(message),
            UiStatus::Success(message) => compact_status_message(message),
            UiStatus::Error(message) => format!("エラー: {}", compact_status_message(message)),
        }
    }
}

impl eframe::App for VoiceDeskApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_close_request(ctx);
        self.process_messages();
        self.process_hotkeys(ctx);
        // ショートカットのキー押下は、フォーカス中ボタンの「クリック」にもなって二重に動くのを
        // 防ぐため、キー読み取りの後・描画の前にウィジェットへ渡さない (RC-3)。
        // evdev 経路でもウィンドウには同じ押下が届くので、経路にかかわらず常に実行する。
        reserve_shortcut_keys(ctx, &self.config.hotkeys);

        let raw_level = self
            .recorder
            .as_ref()
            .map(|recorder| recorder.level())
            .unwrap_or(0.0);
        self.smoothed_level = (self.smoothed_level * 0.75) + (raw_level * 0.25);

        if self.recorder.is_none() && !self.in_flight_jobs.is_active() {
            self.smoothed_level *= 0.90;
        }

        self.draw_main_panel(ctx);
        self.draw_settings_window(ctx);
        self.draw_exit_summary_window(ctx);
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}

fn apply_last_result(persisted: &mut StoredAppState, record: LastResultRecord) {
    persisted.last_result = Some(record);
}

fn apply_preference_changes(
    persisted: &mut StoredAppState,
    config: &AppConfig,
    selected_device: Option<&str>,
    changed: &BTreeSet<PreferenceField>,
) {
    for field in changed {
        match field {
            PreferenceField::UiMode => persisted.ui_mode = config.ui_mode,
            PreferenceField::InputDevice => {
                persisted.input_device = selected_device.map(str::to_owned);
            }
            PreferenceField::Model => persisted.model = Some(config.model.clone()),
            PreferenceField::GpuOffload => persisted.gpu_offload = Some(config.gpu_offload),
        }
    }
}

/// 起動時の入力デバイス一覧の取得結果。
struct InitialDevices {
    devices: Vec<InputDeviceInfo>,
    /// 取得に失敗したときの理由 (成功時は `None`)。
    listing_error: Option<String>,
}

/// 取得結果をアプリが使う形へ変える。失敗しても起動は続けるが (一覧は空)、
/// 失敗を握りつぶして空にせず、理由を残して呼び出し側がログへ出せるようにする (RV-19)。
fn initial_devices(listing: anyhow::Result<Vec<InputDeviceInfo>>) -> InitialDevices {
    match listing {
        Ok(devices) => InitialDevices {
            devices,
            listing_error: None,
        },
        Err(error) => InitialDevices {
            devices: Vec::new(),
            // 原因の連鎖まで残す (`{error:#}`)。
            listing_error: Some(format!("{error:#}")),
        },
    }
}

/// 起動ログに出す、入力デバイスの状況 1 行。
fn initial_device_log(listing_error: Option<&str>, selected: Option<&str>) -> String {
    match (listing_error, selected) {
        (Some(reason), _) => format!("入力デバイス一覧の取得に失敗: {reason}"),
        (None, Some(device)) => format!("入力デバイス: {device}"),
        (None, None) => "利用可能な入力デバイスが見つかりませんでした。".to_string(),
    }
}

fn resolve_initial_device(
    config: &AppConfig,
    persisted: &StoredAppState,
    devices: &[InputDeviceInfo],
) -> Option<String> {
    let preferred: Option<&str> = config
        .input_device
        .as_deref()
        .or(persisted.input_device.as_deref());

    if let Some(device_name) = preferred {
        if devices.iter().any(|device| device.name == device_name) {
            return Some(device_name.to_owned());
        }
    }

    devices
        .iter()
        .find(|device| device.is_default)
        .or_else(|| devices.first())
        .map(|device| device.name.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        CliArgs, GpuOffloadMode, UiMode, WHISPER_MODEL_V3, WHISPER_MODEL_V3_TURBO,
    };
    use clap::Parser;

    #[test]
    fn preference_persistence_only_applies_explicit_ui_changes() {
        let stored = StoredAppState {
            ui_mode: UiMode::Compact,
            input_device: Some("Built-in Mic".to_string()),
            hotkey_toggle: Some("Space".to_string()),
            model: Some(WHISPER_MODEL_V3.to_string()),
            gpu_offload: Some(GpuOffloadMode::Off),
            ..StoredAppState::default()
        };
        let cli = CliArgs::parse_from([
            "voice-app",
            "--ui-mode",
            "debug",
            "--input-device",
            "USB Mic",
            "--model",
            WHISPER_MODEL_V3_TURBO,
            "--gpu-offload",
            "cuda",
            "--start-hotkey",
            "Ctrl+S",
            "--stop-hotkey",
            "Ctrl+E",
        ]);
        let config = AppConfig::from_sources(cli, &stored).unwrap();
        let mut persisted = stored.clone();

        apply_preference_changes(
            &mut persisted,
            &config,
            Some("USB Mic"),
            &BTreeSet::from([PreferenceField::UiMode, PreferenceField::Model]),
        );

        // 明示的に変更した 2 項目だけが反映される。
        assert_eq!(persisted.ui_mode, UiMode::Debug);
        assert_eq!(persisted.model.as_deref(), Some(WHISPER_MODEL_V3_TURBO));
        // CLI 由来の他項目は保存されない。
        assert_eq!(persisted.input_device.as_deref(), Some("Built-in Mic"));
        assert_eq!(persisted.gpu_offload, Some(GpuOffloadMode::Off));
        assert_eq!(persisted.hotkey_toggle.as_deref(), Some("Space"));
        assert!(persisted.hotkey_start.is_none());
        assert!(persisted.hotkey_stop.is_none());
    }

    fn device(name: &str, is_default: bool) -> InputDeviceInfo {
        InputDeviceInfo {
            name: name.to_string(),
            default_sample_rate: 48_000,
            channels: 1,
            is_default,
        }
    }

    #[test]
    fn initial_devices_reports_listing_failure_explicitly() {
        let failure = anyhow::anyhow!("no audio host").context("failed to enumerate devices");
        let initial = initial_devices(Err(failure));

        // 一覧は空のまま起動を続けるが、理由 (原因の連鎖を含む) は失われない。
        assert!(initial.devices.is_empty());
        let reason = initial.listing_error.expect("failure must be kept");
        assert_eq!(reason, "failed to enumerate devices: no audio host");
        assert_eq!(
            initial_device_log(Some(&reason), None),
            "入力デバイス一覧の取得に失敗: failed to enumerate devices: no audio host"
        );
    }

    #[test]
    fn initial_devices_keeps_listed_devices_without_error() {
        let initial = initial_devices(Ok(vec![device("Mic A", true), device("Mic B", false)]));

        assert_eq!(initial.devices.len(), 2);
        assert!(initial.listing_error.is_none());
        assert_eq!(
            initial_device_log(None, Some("Mic A")),
            "入力デバイス: Mic A"
        );
    }

    #[test]
    fn initial_device_log_distinguishes_no_device_from_listing_failure() {
        // 取得は成功したがデバイスが無い場合は、失敗とは別の文言にする。
        assert_eq!(
            initial_device_log(None, None),
            "利用可能な入力デバイスが見つかりませんでした。"
        );
    }

    #[test]
    fn last_result_update_does_not_change_preferences_or_visibility() {
        let stored = StoredAppState {
            ui_mode: UiMode::Debug,
            show_settings: false,
            input_device: Some("Built-in Mic".to_string()),
            hotkey_toggle: Some("Space".to_string()),
            model: Some(WHISPER_MODEL_V3.to_string()),
            gpu_offload: Some(GpuOffloadMode::Off),
            ..StoredAppState::default()
        };
        let mut persisted = stored.clone();

        apply_last_result(
            &mut persisted,
            LastResultRecord::now(
                "preview".to_string(),
                7,
                WHISPER_MODEL_V3_TURBO.to_string(),
                Some("req_test".to_string()),
                true,
                None,
            ),
        );

        assert!(persisted.last_result.is_some());
        assert_eq!(persisted.ui_mode, stored.ui_mode);
        assert_eq!(persisted.show_settings, stored.show_settings);
        assert_eq!(persisted.input_device, stored.input_device);
        assert_eq!(persisted.hotkey_toggle, stored.hotkey_toggle);
        assert_eq!(persisted.model, stored.model);
        assert_eq!(persisted.gpu_offload, stored.gpu_offload);
    }

    // ---- 録音可否 (D3) ----
}
