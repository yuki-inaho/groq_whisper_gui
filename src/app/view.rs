//! 状態に依存しない描画補助・表示用の関数。`VoiceDeskApp` の内部状態は持たない。

use crate::config::{GpuOffloadMode, WHISPER_MODEL_V3, WHISPER_MODEL_V3_TURBO};
use eframe::egui;
use std::time::Duration;

pub(super) fn format_duration(duration: Duration) -> String {
    let total_seconds = duration.as_secs();
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    let centis = duration.subsec_millis() / 10;
    format!("{minutes:02}:{seconds:02}.{centis:02}")
}

pub(super) fn display_device_name(device_name: Option<&str>) -> String {
    match device_name {
        Some(name) if name.eq_ignore_ascii_case("default") => "既定のマイク".to_string(),
        Some(name) if !name.trim().is_empty() => name.to_string(),
        _ => "既定のマイク".to_string(),
    }
}

pub(super) fn compact_status_message(message: &str) -> String {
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

pub(super) fn advance_result_index(current: Option<u64>) -> u64 {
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

pub(super) fn draw_status_indicator(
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
pub(super) struct StatusIndicatorRects {
    status: egui::Rect,
    result: egui::Rect,
}

/// 「転写中のコピーは完了まで保留」トグル行を描画する。
/// 状態は持たず、操作結果だけを返す（状態更新は呼び出し側）。
/// `pending` が真のとき、コピー予約中であることを同じ行に表示する。
///
/// 戻り値の `inner` はチェックボックスが操作されたときの新しい値（操作がなければ
/// `None`）、`response.rect` は行全体の矩形。
pub(super) fn draw_copy_guard_row(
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

pub(super) fn whisper_model_choices() -> [(&'static str, &'static str); 2] {
    [
        (WHISPER_MODEL_V3_TURBO, "Whisper v3 Turbo (高速)"),
        (WHISPER_MODEL_V3, "Whisper v3 (高精度)"),
    ]
}

pub(super) fn whisper_model_label(model: &str) -> String {
    whisper_model_choices()
        .iter()
        .find(|(value, _)| *value == model)
        .map(|(_, label)| (*label).to_string())
        .unwrap_or_else(|| format!("カスタム: {model}"))
}

pub(super) fn gpu_offload_choices() -> [GpuOffloadMode; 6] {
    [
        GpuOffloadMode::Off,
        GpuOffloadMode::Auto,
        GpuOffloadMode::Cuda,
        GpuOffloadMode::Qsv,
        GpuOffloadMode::Amf,
        GpuOffloadMode::Vaapi,
    ]
}

pub(super) fn gpu_offload_label(mode: GpuOffloadMode) -> &'static str {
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
