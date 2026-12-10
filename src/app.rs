use crate::audio::{self, AudioCaptureRequest, InputDeviceInfo, RecordingSession};
use crate::config::{AppConfig, GpuOffloadMode, UiMode, WHISPER_MODEL_V3, WHISPER_MODEL_V3_TURBO};
use crate::copy_guard::{CopyGuard, CopyRequestDecision, SuccessCopy};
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
mod shortcuts;

use job::{
    apply_job_aborted, can_start_recording, run_transcription_worker, CompletedJob, InFlightJobs,
};
use log::LogBuffer;
use shortcuts::{
    is_quit_key, reserve_shortcut_keys, select_shortcuts, shortcut_status_text,
    window_keys_from_events, KeyboardHealth, ShortcutBackend,
};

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
        let devices = audio::list_input_devices().unwrap_or_default();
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
        app.append_log("UI テーマ: light".to_string());
        match ui_font {
            Some(path) => app.append_log(format!("UI フォント: {}", path.display())),
            None => app.append_log(
                "日本語 UI フォントを自動検出できませんでした。システムの既定フォントを使います。"
                    .to_string(),
            ),
        }
        app.append_log(format!(
            "ショートカット: {}",
            app.config.hotkeys.description()
        ));

        if let Some(device) = &app.selected_device {
            app.append_log(format!("入力デバイス: {device}"));
        } else {
            app.append_log("利用可能な入力デバイスが見つかりませんでした。".to_string());
        }

        if app.config.api_key.is_none() {
            app.append_log(
                "GROQ_API_KEY が未設定です。録音はできますが、転写 API 呼び出しは失敗します。"
                    .to_string(),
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
                                    "転写に失敗したため、予約していたコピーを取り消しました（前回の結果はコピーしません）。".to_string(),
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
            self.append_log("予約していたコピーを新しい転写結果で実行します。".to_string());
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

        if let Err(error) = self.persist_last_result() {
            self.append_log(format!("設定保存失敗: {error}"));
        }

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
            self.append_log("Groq 応答 JSON をデバッグログに保持しました。".to_string());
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
                    self.status = UiStatus::Success(
                        "直前の文字起こしをクリップボードへコピーしました。".to_string(),
                    );
                    self.append_log(
                        "直前の文字起こしをクリップボードへコピーしました。".to_string(),
                    );
                }
            }
            CopyRequestDecision::Defer => {
                self.append_log(
                    "転写中のためコピーを予約しました。完了後に新しい結果をコピーします。"
                        .to_string(),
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
                "トグル OFF により予約していたコピーを取り消しました（前回の結果はコピーしません）。"
                    .to_string(),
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

                self.append_log("入力デバイス一覧を更新しました。".to_string());
            }
            Err(error) => {
                self.status = UiStatus::Error(error.to_string());
                self.append_log(format!("入力デバイス更新失敗: {error}"));
            }
        }
    }

    /// 転写結果だけを保存する。CLI / 環境変数による実行時上書きや、設定画面の
    /// 表示状態は保存しない。
    fn persist_last_result(&mut self) -> anyhow::Result<()> {
        persistence::save_state(&self.persisted)
    }

    /// 設定画面でユーザーが実際に変更した項目だけを保存する。
    fn persist_preferences(&mut self, changed: &BTreeSet<PreferenceField>) -> anyhow::Result<()> {
        apply_preference_changes(
            &mut self.persisted,
            &self.config,
            self.selected_device.as_deref(),
            changed,
        );
        persistence::save_state(&self.persisted)
    }

    /// ユーザー操作で設定画面の表示状態が変わった時だけ保存する。
    /// 起動時の `--show-settings` は実行時上書きであり、永続値へは反映しない。
    fn set_show_settings(&mut self, show: bool) {
        if self.show_settings == show {
            return;
        }

        self.show_settings = show;
        self.persisted.show_settings = show;
        if let Err(error) = persistence::save_state(&self.persisted) {
            self.append_log(format!("設定保存失敗: {error}"));
        }
    }

    fn append_log(&mut self, message: String) {
        self.logs.push(&message);
    }

    fn start_recording(&mut self) {
        if let Err(reason) = can_start_recording(self.recorder.is_some(), &self.in_flight_jobs) {
            self.append_log(reason.to_string());
            return;
        }

        let request = AudioCaptureRequest {
            preferred_device_name: self.selected_device.clone(),
            encoder_settings: self.config.encoder_settings(),
        };

        match audio::start_recording(request) {
            Ok(session) => {
                self.append_log("録音を開始しました。".to_string());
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
        self.status = UiStatus::Processing("録音停止。音声ファイルを確定しています。".to_string());

        // `RecordingSession` holds a `cpal::Stream`, which is `!Send` on ALSA/
        // JACK backends. Finalize the recording on the current (UI) thread so
        // only the `Send`-safe `CompletedRecording` crosses the thread boundary.
        let _ = tx.send(AppMessage::Stage(
            "録音停止。音声ファイルを確定しています。".to_string(),
        ));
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
        if is_quit_key(key) {
            self.request_exit(ctx);
            return true;
        }

        match self.config.hotkeys.trigger(key, modifiers) {
            Some(crate::hotkey::HotkeyAction::Toggle) => {
                self.toggle_recording();
                true
            }
            Some(crate::hotkey::HotkeyAction::Start) => {
                if self.recorder.is_none() {
                    self.start_recording();
                }
                true
            }
            Some(crate::hotkey::HotkeyAction::Stop) => {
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

    fn draw_main_panel(&mut self, ctx: &egui::Context) {
        let is_recording = self.recorder.is_some();
        let status_text = self.status_text();
        let selected_device = display_device_name(self.selected_device.as_deref());
        let shortcut_status = shortcut_status_text(
            self.shortcut_backend.window_reason(),
            self.keyboard_health.route(),
            self.keyboard_health.live(),
        );

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("音声文字起こし");
            ui.label(
                "録音を停止すると Groq Whisper に送信し、結果をクリップボードへコピーします。",
            );
            ui.add_space(4.0);

            ui.add(
                egui::Label::new(format!(
                    "録音: {} / 終了: Esc または Q / {shortcut_status}",
                    self.config.hotkeys.description()
                ))
                .wrap(true),
            );

            ui.horizontal(|ui| {
                let record_button_label = if is_recording {
                    "録音停止"
                } else {
                    "録音開始"
                };
                if ui
                    .add_enabled(
                        is_recording
                            || can_start_recording(is_recording, &self.in_flight_jobs).is_ok(),
                        egui::Button::new(record_button_label),
                    )
                    .clicked()
                {
                    self.toggle_recording();
                }

                if ui.button("設定").clicked() {
                    self.set_show_settings(true);
                }

                if ui
                    .add_enabled(
                        !self.transcript_text.is_empty(),
                        egui::Button::new("クリップボードへコピー"),
                    )
                    .on_hover_text("直前の文字起こし結果をクリップボードへコピーします。")
                    .clicked()
                {
                    self.request_manual_copy();
                }
            });

            let copy_guard_row = draw_copy_guard_row(
                ui,
                self.copy_guard.is_enabled(),
                self.copy_guard.is_pending(),
            );
            if let Some(enabled) = copy_guard_row.inner {
                self.set_copy_guard_enabled(enabled);
            }

            ui.separator();
            draw_status_indicator(ui, self.smoothed_level, self.result_index, &status_text);
            ui.label(format!("マイク: {selected_device}"));

            if let Some(last_result) = &self.persisted.last_result {
                ui.separator();
                ui.label(format!("最終更新: {}", last_result.occurred_at_local));
                ui.label(format!(
                    "クリップボード更新: {}",
                    if last_result.copied_to_clipboard {
                        "成功"
                    } else {
                        "未更新または失敗"
                    }
                ));
                ui.label(format!("前回文字数: {}", last_result.chars));
                if let Some(request_id) = &last_result.request_id {
                    ui.label(format!("前回 request_id: {request_id}"));
                }
            }

            if matches!(self.config.ui_mode, UiMode::Debug) {
                ui.separator();
                ui.label("転写結果");
                let mut transcript = self.transcript_text.clone();
                ui.add_enabled(
                    false,
                    egui::TextEdit::multiline(&mut transcript)
                        .desired_rows(12)
                        .desired_width(f32::INFINITY),
                );

                ui.separator();
                ui.label("デバッグログ");
                let mut logs = self.logs.joined();
                ui.add_enabled(
                    false,
                    egui::TextEdit::multiline(&mut logs)
                        .desired_rows(10)
                        .desired_width(f32::INFINITY),
                );
            }
        });
    }

    fn draw_settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }

        let mut open = self.show_settings;
        let mut changed = BTreeSet::new();
        let device_entries = self.devices.clone();

        egui::Window::new("設定")
            .open(&mut open)
            .resizable(true)
            .show(ctx, |ui| {
                if ui.button("入力デバイス一覧を更新").clicked() {
                    self.refresh_devices();
                }

                egui::ComboBox::from_label("入力デバイス")
                    .selected_text(
                        self.selected_device
                            .clone()
                            .unwrap_or_else(|| "既定入力デバイス".to_string()),
                    )
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_value(
                                &mut self.selected_device,
                                None,
                                "既定入力デバイスを使用",
                            )
                            .changed()
                        {
                            changed.insert(PreferenceField::InputDevice);
                        }

                        for device in &device_entries {
                            if ui
                                .selectable_value(
                                    &mut self.selected_device,
                                    Some(device.name.clone()),
                                    device.label(),
                                )
                                .changed()
                            {
                                changed.insert(PreferenceField::InputDevice);
                            }
                        }
                    });

                ui.separator();
                ui.label("UI モード");
                if ui
                    .selectable_value(&mut self.config.ui_mode, UiMode::Compact, "Compact")
                    .changed()
                {
                    changed.insert(PreferenceField::UiMode);
                }
                if ui
                    .selectable_value(&mut self.config.ui_mode, UiMode::Debug, "Debug")
                    .changed()
                {
                    changed.insert(PreferenceField::UiMode);
                }

                ui.separator();
                egui::ComboBox::from_label("Whisper モデル")
                    .selected_text(whisper_model_label(&self.config.model))
                    .show_ui(ui, |ui| {
                        for (model, label) in whisper_model_choices() {
                            if ui
                                .selectable_value(&mut self.config.model, model.to_string(), label)
                                .changed()
                            {
                                changed.insert(PreferenceField::Model);
                            }
                        }
                    });

                egui::ComboBox::from_label("GPU オフロード")
                    .selected_text(gpu_offload_label(self.config.gpu_offload))
                    .show_ui(ui, |ui| {
                        for mode in gpu_offload_choices() {
                            if ui
                                .selectable_value(
                                    &mut self.config.gpu_offload,
                                    mode,
                                    gpu_offload_label(mode),
                                )
                                .changed()
                            {
                                changed.insert(PreferenceField::GpuOffload);
                            }
                        }
                    });
                ui.add(egui::Label::new(self.config.gpu_offload.note()).wrap(true));

                ui.label(format!(
                    "エンコード形式: {} / {} kbps / {} Hz / {} ch",
                    self.config.encoder_format.label(),
                    self.config.bitrate_kbps,
                    self.config.output_sample_rate,
                    self.config.output_channels
                ));
                ui.label(format!(
                    "応答形式: {}",
                    self.config.response_format.api_value()
                ));
                ui.label(format!(
                    "クリップボード自動反映: {}",
                    if self.config.copy_to_clipboard {
                        "有効"
                    } else {
                        "無効"
                    }
                ));
            });

        if open != self.show_settings {
            self.set_show_settings(open);
        }
        if !changed.is_empty() {
            if let Err(error) = self.persist_preferences(&changed) {
                self.append_log(format!("設定保存失敗: {error}"));
            }
        }
    }

    fn draw_exit_summary_window(&mut self, ctx: &egui::Context) {
        if !self.show_exit_summary {
            return;
        }

        let mut open = true;
        egui::Window::new("終了確認")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("このまま終了しますか？").strong());
                ui.add_space(6.0);
                ui.add(egui::Label::new("この起動中に成功した Groq Whisper API 呼び出しの推定利用量です。Groq の音声文字起こしはトークンではなく音声時間ベースで課金されるため、料金は録音時間からの推定です。").wrap(true));
                ui.add_space(6.0);

                if self.session_usage.is_empty() {
                    ui.label("今回の起動中に成功したAPI呼び出しはありません。");
                } else {
                    ui.label(format!(
                        "APIリクエスト数: {}",
                        self.session_usage.total_requests()
                    ));
                    ui.label(format!(
                        "実録音時間: {}",
                        usage::format_seconds(self.session_usage.total_actual_seconds())
                    ));
                    ui.label(format!(
                        "課金対象時間: {}",
                        usage::format_seconds(self.session_usage.total_billable_seconds())
                    ));
                    ui.label(format!(
                        "推定合計: {}",
                        usage::format_usd(self.session_usage.estimated_total_cost_usd())
                    ));

                    ui.separator();
                    for (model, model_usage) in self.session_usage.model_usages() {
                        let cost = model_usage
                            .estimated_cost_usd(model)
                            .map(usage::format_usd)
                            .unwrap_or_else(|| "単価不明".to_string());
                        ui.label(format!(
                            "{}: {} request / 実音声 {} / 課金対象 {} / 推定 {}",
                            whisper_model_label(model),
                            model_usage.requests,
                            usage::format_seconds(model_usage.actual_seconds),
                            usage::format_seconds(model_usage.billable_seconds),
                            cost
                        ));
                    }

                    if self.session_usage.has_unknown_price() {
                        ui.add(egui::Label::new("単価不明のモデルは推定合計に含めていません。").wrap(true));
                    }
                }

                ui.add_space(6.0);
                ui.add(egui::Label::new("実際の請求額はクレジット、割引、価格変更、失敗リクエストの扱いにより異なる可能性があります。最終確認は Groq Console の Usage / Billing で行ってください。").wrap(true));
                ui.add_space(6.0);
                ui.add(egui::Label::new("このダイアログを開いた状態で Q または Esc をもう一度押しても終了できます。").wrap(true));
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if ui.button("アプリに戻る").clicked() {
                        self.show_exit_summary = false;
                    }

                    if ui.button("終了する（Q / Esc）").clicked() {
                        self.confirm_exit(ctx);
                    }
                });
            });

        if !open {
            self.show_exit_summary = false;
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

fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    let centis = duration.subsec_millis() / 10;
    format!("{minutes:02}:{seconds:02}.{centis:02}")
}

fn display_device_name(device_name: Option<&str>) -> String {
    match device_name {
        Some(name) if name.eq_ignore_ascii_case("default") => "既定のマイク".to_string(),
        Some(name) if !name.trim().is_empty() => name.to_string(),
        _ => "既定のマイク".to_string(),
    }
}

fn compact_status_message(message: &str) -> String {
    if message.contains("GROQ_API_KEY") {
        return "API キーが未設定です".to_string();
    }

    if message.contains("Groq API") || message.contains("送信") {
        return "文字起こし中".to_string();
    }

    if message.contains("録音停止") || message.contains("確定") {
        return "音声を保存中".to_string();
    }

    if message.contains("LameMp3Encoder") || message.contains("lame failed") {
        return "MP3 変換に失敗しました".to_string();
    }

    const MAX_CHARS: usize = 42;
    let char_count = message.chars().count();
    if char_count <= MAX_CHARS {
        return message.to_string();
    }

    let mut shortened: String = message.chars().take(MAX_CHARS).collect();
    shortened.push('…');
    shortened
}

fn advance_result_index(current: Option<u64>) -> u64 {
    current.map_or(0, |index| index.saturating_add(1))
}

const RESULT_INDICATOR_COLORS: [egui::Color32; 6] = [
    egui::Color32::from_rgb(65, 145, 230),
    egui::Color32::from_rgb(56, 160, 105),
    egui::Color32::from_rgb(232, 150, 50),
    egui::Color32::from_rgb(150, 100, 215),
    egui::Color32::from_rgb(40, 165, 170),
    egui::Color32::from_rgb(215, 100, 150),
];

fn result_indicator_color(result_index: Option<u64>) -> egui::Color32 {
    match result_index {
        Some(index) => {
            let palette_index = (index % RESULT_INDICATOR_COLORS.len() as u64) as usize;
            RESULT_INDICATOR_COLORS[palette_index]
        }
        None => egui::Color32::from_rgb(180, 188, 192),
    }
}

fn result_indicator_label(result_index: Option<u64>) -> String {
    match result_index {
        Some(index) => format!("#{index}"),
        None => "#--".to_string(),
    }
}

fn result_indicator_tooltip(result_index: Option<u64>) -> String {
    match result_index {
        Some(index) => format!("転写結果 #{index}。結果が増えると色と番号が変わります。"),
        None => "転写結果はまだありません。結果ごとに色と番号が変わります。".to_string(),
    }
}

fn draw_status_indicator(
    ui: &mut egui::Ui,
    level: f32,
    result_index: Option<u64>,
    status_text: &str,
) -> StatusIndicatorRects {
    let mut rects = StatusIndicatorRects {
        status: egui::Rect::NOTHING,
        result: egui::Rect::NOTHING,
    };

    ui.horizontal(|ui| {
        let size = egui::vec2(18.0, 18.0);

        let (level_rect, level_response) = ui.allocate_exact_size(size, egui::Sense::hover());
        ui.painter()
            .circle_filled(level_rect.center(), 7.0, level_color(level));
        let _ = level_response
            .on_hover_text(format!("録音レベル: {:.0}%", level.clamp(0.0, 1.0) * 100.0));

        ui.label(":");

        // 右端バッジの実幅を先に測り、ステータス側の幅を逆算して確保する。
        // right_to_left だけでは、長いステータスが確保した領域へバッジが重なる。
        let result_label = result_indicator_label(result_index);
        let result_font = egui::TextStyle::Body.resolve(ui.style());
        let result_label_width = ui
            .painter()
            .layout_no_wrap(result_label.clone(), result_font, ui.visuals().text_color())
            .size()
            .x;
        let badge_width = size.x + 6.0 + result_label_width;
        let status_width = (ui.available_width() - badge_width - 8.0).max(60.0);
        let status_response = ui
            .allocate_ui_with_layout(
                egui::vec2(status_width, size.y),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(egui::RichText::new(status_text).strong()).truncate(true),
                    )
                },
            )
            .inner;
        rects.status = status_response.rect;
        let _ = status_response.on_hover_text(status_text);

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let (result_rect, result_response) = ui.allocate_exact_size(size, egui::Sense::hover());
            ui.painter().circle_filled(
                result_rect.center(),
                7.0,
                result_indicator_color(result_index),
            );
            rects.result = result_rect;
            let _ = result_response.on_hover_text(result_indicator_tooltip(result_index));
            ui.add_space(6.0);
            ui.label(egui::RichText::new(result_label).strong());
        });
    });

    rects
}

#[derive(Debug, Clone, Copy)]
struct StatusIndicatorRects {
    status: egui::Rect,
    result: egui::Rect,
}

/// 「転写中のコピーは完了まで保留」トグル行を描画する。
/// 状態は持たず、操作結果だけを返す（状態更新は呼び出し側）。
/// `pending` が真のとき、コピー予約中であることを同じ行に表示する。
///
/// 戻り値の `inner` はチェックボックスが操作されたときの新しい値（操作がなければ
/// `None`）、`response.rect` は行全体の矩形。
fn draw_copy_guard_row(
    ui: &mut egui::Ui,
    mut enabled: bool,
    pending: bool,
) -> egui::InnerResponse<Option<bool>> {
    ui.horizontal(|ui| {
        let toggled = ui
            .checkbox(&mut enabled, "転写中のコピーは完了まで保留")
            .on_hover_text(
                "ON のとき、文字起こし中のコピー操作は前回の結果をコピーせず、完了後に新しい結果をコピーします。",
            )
            .changed();
        if pending {
            ui.label("コピー予約中（完了後にコピー）");
        }
        toggled.then_some(enabled)
    })
}

fn level_color(level: f32) -> egui::Color32 {
    let level = level.clamp(0.0, 1.0);

    if level < 0.03 {
        return egui::Color32::from_rgb(170, 190, 196);
    }

    if level < 0.35 {
        return egui::Color32::from_rgb(76, 180, 120);
    }

    if level < 0.70 {
        return egui::Color32::from_rgb(238, 183, 54);
    }

    egui::Color32::from_rgb(231, 96, 54)
}

fn whisper_model_choices() -> [(&'static str, &'static str); 2] {
    [
        (WHISPER_MODEL_V3_TURBO, "Whisper v3 Turbo (高速)"),
        (WHISPER_MODEL_V3, "Whisper v3 (高精度)"),
    ]
}

fn whisper_model_label(model: &str) -> String {
    whisper_model_choices()
        .iter()
        .find(|(value, _)| *value == model)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| format!("カスタム: {model}"))
}

fn gpu_offload_choices() -> [GpuOffloadMode; 6] {
    [
        GpuOffloadMode::Off,
        GpuOffloadMode::Auto,
        GpuOffloadMode::Cuda,
        GpuOffloadMode::Qsv,
        GpuOffloadMode::Amf,
        GpuOffloadMode::Vaapi,
    ]
}

fn gpu_offload_label(mode: GpuOffloadMode) -> &'static str {
    match mode {
        GpuOffloadMode::Off => "off (CPU のみ)",
        GpuOffloadMode::Auto => "auto",
        GpuOffloadMode::Cuda => "cuda (NVIDIA)",
        GpuOffloadMode::Qsv => "qsv (Intel)",
        GpuOffloadMode::Amf => "amf (AMD)",
        GpuOffloadMode::Vaapi => "vaapi (Linux)",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CliArgs;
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

    #[test]
    fn result_index_starts_at_zero_and_increments_per_successful_result() {
        let first = advance_result_index(None);
        let second = advance_result_index(Some(first));
        let third = advance_result_index(Some(second));

        assert_eq!(first, 0);
        assert_eq!(second, 1);
        assert_eq!(third, 2);
        assert_eq!(result_indicator_label(Some(first)), "#0");
        assert_eq!(result_indicator_label(Some(second)), "#1");
    }

    #[test]
    fn result_color_cycles_after_palette_length_while_label_keeps_increasing() {
        let palette_len = RESULT_INDICATOR_COLORS.len() as u64;

        assert_eq!(
            result_indicator_color(None),
            egui::Color32::from_rgb(180, 188, 192)
        );
        assert_eq!(result_indicator_color(Some(0)), RESULT_INDICATOR_COLORS[0]);
        assert_eq!(
            result_indicator_color(Some(palette_len - 1)),
            RESULT_INDICATOR_COLORS[RESULT_INDICATOR_COLORS.len() - 1]
        );
        assert_eq!(
            result_indicator_color(Some(palette_len)),
            RESULT_INDICATOR_COLORS[0]
        );
        assert_eq!(
            result_indicator_label(Some(palette_len)),
            format!("#{palette_len}")
        );
    }

    #[test]
    fn result_indicator_has_a_placeholder_before_the_first_result() {
        assert_eq!(result_indicator_label(None), "#--");
        assert!(result_indicator_tooltip(None).contains("まだありません"));
        assert!(result_indicator_tooltip(Some(3)).contains("#3"));
    }

    #[test]
    fn long_status_does_not_overlap_result_badge() {
        let ctx = egui::Context::default();
        let mut rects = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(430.0, 300.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    rects = Some(draw_status_indicator(
                        ui,
                        0.1,
                        Some(123_456_789),
                        "文字起こし完了。長いステータスメッセージが表示されている状態です",
                    ));
                });
            },
        );

        let rects = rects.expect("status indicator must be laid out");
        assert!(
            rects.status.right() <= rects.result.left() + 0.5,
            "status and result badge overlap: status={:?}, result={:?}",
            rects.status,
            rects.result
        );
        assert!(
            rects.result.right() <= 430.0,
            "result badge must stay inside the window: {:?}",
            rects.result
        );
    }

    /// トグル行（コピー予約中の表示つき）を幅 `window_width` のウィンドウで描画し、
    /// 行の右端 x 座標を返す。
    fn copy_guard_row_right_edge(ctx: &egui::Context, window_width: f32) -> f32 {
        let mut rect = None;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(window_width, 300.0),
                )),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    rect = Some(draw_copy_guard_row(ui, true, true).response.rect);
                });
            },
        );

        rect.expect("copy guard row must be laid out").right()
    }

    #[test]
    fn copy_guard_row_fits_minimum_window_width_while_pending() {
        // `main.rs` の `with_min_inner_size` と同じ最小ウィンドウ幅。
        const MIN_WINDOW_WIDTH: f32 = 430.0;

        // 既定フォントは日本語グリフを持たず、幅を過小評価し得るため参考条件。
        let default_ctx = egui::Context::default();
        let default_right = copy_guard_row_right_edge(&default_ctx, MIN_WINDOW_WIDTH);

        // 実アプリと同じ余白・日本語フォント。フォントが見つからない環境では、
        // 余白だけが実アプリと同じ条件になる（`loaded_font` が `None`）。
        let app_ctx = egui::Context::default();
        let loaded_font = crate::ui::configure(&app_ctx);
        let app_right = copy_guard_row_right_edge(&app_ctx, MIN_WINDOW_WIDTH);

        assert!(
            default_right <= MIN_WINDOW_WIDTH,
            "copy guard row overflows with default fonts: right={default_right}"
        );
        assert!(
            app_right <= MIN_WINDOW_WIDTH,
            "copy guard row overflows with app style: right={app_right}, font={loaded_font:?}"
        );
    }

    // ---- 録音可否 (D3) ----

    #[test]
    fn display_device_name_hides_default_internal_name() {
        assert_eq!(display_device_name(Some("default")), "既定のマイク");
        assert_eq!(display_device_name(None), "既定のマイク");
    }

    #[test]
    fn whisper_model_label_names_supported_models() {
        assert_eq!(
            whisper_model_label(WHISPER_MODEL_V3_TURBO),
            "Whisper v3 Turbo (高速)"
        );
        assert_eq!(whisper_model_label(WHISPER_MODEL_V3), "Whisper v3 (高精度)");
    }
}
