//! 画面の描画 (メインパネル・設定ウィンドウ・終了サマリ)。状態の更新は `VoiceDeskApp` の
//! 操作メソッドへ委ねる。

use super::job::can_start_recording;
use super::shortcuts::shortcut_status_text;
use super::view::{
    display_device_name, draw_copy_guard_row, draw_status_indicator, gpu_offload_choices,
    gpu_offload_label, whisper_model_choices, whisper_model_label,
};
use super::{PreferenceField, VoiceDeskApp};
use crate::config::UiMode;
use crate::usage;
use eframe::egui;
use std::collections::BTreeSet;

impl VoiceDeskApp {
    pub(super) fn draw_main_panel(&mut self, ctx: &egui::Context) {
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

    pub(super) fn draw_settings_window(&mut self, ctx: &egui::Context) {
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

    pub(super) fn draw_exit_summary_window(&mut self, ctx: &egui::Context) {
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
