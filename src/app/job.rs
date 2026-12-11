//! 転写ジョブ (録音確定から結果通知まで) の状態とワーカー。
//!
//! GUI から独立してテストできるよう、HTTP 呼び出しは関数引数で受け取る。

use super::{AppMessage, UiStatus};
use crate::audio::CompletedRecording;
use crate::copy_guard::CopyGuard;
use crate::encoder::EncodedAudio;
use crate::transcriber::{TranscriberConfig, TranscriptionResult};
use anyhow::anyhow;
use crossbeam_channel::Sender;
use std::fs;
use std::path::Path;

#[derive(Debug)]
pub(super) struct CompletedJob {
    pub(super) recording: CompletedRecording,
    pub(super) transcript: TranscriptionResult,
    pub(super) model: String,
}

/// 実行中の転写ジョブ数。`UiStatus` の表示上書きに影響されない、コピー保留判定専用の状態。
///
/// 並行ジョブでも件数で数えるため、先行ジョブが終了しても後続ジョブが残る間は
/// 転写中と判定する（全ジョブ終了まで保つ）。
#[derive(Debug, Default)]
pub(super) struct InFlightJobs(usize);

impl InFlightJobs {
    pub(super) fn start(&mut self) {
        self.0 += 1;
    }

    pub(super) fn finish(&mut self) {
        self.0 = self.0.saturating_sub(1);
    }

    pub(super) fn is_active(&self) -> bool {
        self.0 > 0
    }
}

/// 録音を開始できるか。表示 (`UiStatus`) ではなく、ドメイン状態 (録音中か・実行中ジョブ数) だけで決める。
/// 開始できないときは、利用者へ見せる理由を返す。
pub(super) fn can_start_recording(
    recording: bool,
    jobs: &InFlightJobs,
) -> Result<(), &'static str> {
    if recording {
        Err("すでに録音中です。")
    } else if jobs.is_active() {
        Err("転写処理中のため録音を開始できません（完了後にもう一度押してください）。")
    } else {
        Ok(())
    }
}

/// 転写ワーカーの異常終了を反映した結果。呼び出し側は `status` を表示へ、`logs` をログへ適用するだけ。
#[derive(Debug)]
pub(super) struct JobAbortedEffects {
    pub(super) status: UiStatus,
    pub(super) logs: Vec<String>,
}

/// `AppMessage::JobAborted` を処理する: 実行中ジョブを 1 件終了し、コピー予約を取り消し、
/// 録音を再開できる状態 (Error 表示) へ戻す。
pub(super) fn apply_job_aborted(
    jobs: &mut InFlightJobs,
    copy_guard: &mut CopyGuard,
) -> JobAbortedEffects {
    jobs.finish();
    let mut logs = vec!["転写処理が異常終了しました（JobFinished 未受信）。".to_string()];
    if copy_guard.resolve_failure() {
        logs.push(
            "転写処理が異常終了したため、予約していたコピーを取り消しました（前回の結果はコピーしません）。"
                .to_string(),
        );
    }
    JobAbortedEffects {
        status: UiStatus::Error("転写処理が異常終了しました。".to_string()),
        logs,
    }
}

/// 転写ワーカーが `JobFinished` を送らずに終了（panic 等）したとき、Drop で
/// `AppMessage::JobAborted` を送る番兵。正常終了時は `disarm` で送信を無効化する。
struct JobAbortGuard {
    tx: Option<Sender<AppMessage>>,
}

impl JobAbortGuard {
    fn new(tx: Sender<AppMessage>) -> Self {
        Self { tx: Some(tx) }
    }

    /// ジョブが `JobFinished` を送り終えた後に呼び、Drop での `JobAborted` 送信を無効化する。
    fn disarm(mut self) {
        self.tx = None;
    }
}

impl Drop for JobAbortGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(AppMessage::JobAborted);
        }
    }
}

/// 転写ジョブのワーカー本体。GUI から独立してテストできるよう、HTTP 呼び出しを
/// 関数引数として受け取る。`keep_audio=false` のときは成功・失敗に関わらず
/// 一時音声ファイルを削除し、削除自体の失敗だけをログへ残す。
fn finish_transcription_job<F>(
    recording: CompletedRecording,
    transcriber_config: Option<TranscriberConfig>,
    keep_audio: bool,
    transcribe: F,
    tx: &Sender<AppMessage>,
) where
    F: FnOnce(&TranscriberConfig, &EncodedAudio) -> anyhow::Result<TranscriptionResult>,
{
    let cleanup_path = recording.encoded_audio.path.clone();
    let result = (|| -> anyhow::Result<Box<CompletedJob>> {
        // キーが無ければ送信しないので、「送信します」の Stage より前に確認する。
        let api =
            transcriber_config.ok_or_else(|| anyhow!("GROQ_API_KEY が設定されていません。"))?;
        let model = api.model.clone();

        let file_size_kb = recording.encoded_audio.byte_len as f64 / 1024.0;
        let _ = tx.send(AppMessage::Stage(format!(
            "Groq API へ送信します: {} / {:.1} KiB / {:.2} 秒 (device: {}, sr: {} Hz, ch: {}, samples: {})",
            recording.encoded_audio.file_name,
            file_size_kb,
            recording.duration.as_secs_f32(),
            recording.device_name,
            recording.input_sample_rate,
            recording.input_channels,
            recording.captured_samples,
        )));

        let transcript = transcribe(&api, &recording.encoded_audio)?;
        Ok(Box::new(CompletedJob {
            recording,
            transcript,
            model,
        }))
    })()
    .map_err(|error| error.to_string());

    if !keep_audio {
        if let Err(error) = cleanup_audio_file(&cleanup_path) {
            let _ = tx.send(AppMessage::Log(format!(
                "一時音声ファイルを削除できませんでした: {} ({error})",
                cleanup_path.display()
            )));
        }
    }

    let _ = tx.send(AppMessage::JobFinished(result));
}

/// 転写ワーカースレッドの本体。panic 等で `JobFinished` を送れずに終了しても、
/// `JobAbortGuard` の Drop が `JobAborted` で通知する。
pub(super) fn run_transcription_worker<F>(
    recording: CompletedRecording,
    transcriber_config: Option<TranscriberConfig>,
    keep_audio: bool,
    transcribe: F,
    tx: Sender<AppMessage>,
) where
    F: FnOnce(&TranscriberConfig, &EncodedAudio) -> anyhow::Result<TranscriptionResult>,
{
    let guard = JobAbortGuard::new(tx.clone());
    finish_transcription_job(recording, transcriber_config, keep_audio, transcribe, &tx);
    guard.disarm();
}

fn cleanup_audio_file(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{EncoderFormat, WHISPER_MODEL_V3_TURBO};
    use crate::copy_guard::CopyRequestDecision;
    use crossbeam_channel::unbounded;
    use std::time::Duration;

    fn test_transcriber_config() -> TranscriberConfig {
        TranscriberConfig {
            api_key: "test-key".to_string(),
            base_url: "http://127.0.0.1:1".to_string(),
            model: WHISPER_MODEL_V3_TURBO.to_string(),
            language: Some("ja".to_string()),
            prompt: None,
            response_format: crate::config::ResponseFormat::Json,
            temperature: 0.0,
            word_timestamps: false,
            segment_timestamps: false,
            request_timeout_secs: 1,
        }
    }

    fn sample_recording(path: &Path) -> CompletedRecording {
        fs::write(path, b"mock audio").expect("write mock audio");
        CompletedRecording {
            device_name: "Mock Mic".to_string(),
            input_sample_rate: 16_000,
            input_channels: 1,
            captured_samples: 1_600,
            duration: Duration::from_millis(100),
            encoded_audio: EncodedAudio {
                path: path.to_path_buf(),
                format: EncoderFormat::Mp3,
                file_name: "capture.mp3".to_string(),
                byte_len: 10,
            },
        }
    }

    fn temp_audio_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "groq-whisper-app-test-{label}-{}-{}.mp3",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ))
    }

    #[test]
    fn failed_transcription_removes_temporary_audio_when_not_kept() {
        let path = temp_audio_path("cleanup-failure");
        let recording = sample_recording(&path);
        let (tx, rx) = unbounded();

        finish_transcription_job(
            recording,
            Some(test_transcriber_config()),
            false,
            |_, _| Err(anyhow!("mock transcription failure")),
            &tx,
        );

        assert!(!path.exists(), "failed job must remove temporary audio");
        let messages: Vec<AppMessage> = rx.try_iter().collect();
        assert!(matches!(messages.first(), Some(AppMessage::Stage(_))));
        assert!(matches!(
            messages.last(),
            Some(AppMessage::JobFinished(Err(_)))
        ));
    }

    #[test]
    fn missing_api_key_fails_without_send_stage() {
        let path = temp_audio_path("missing-key");
        let recording = sample_recording(&path);
        let (tx, rx) = unbounded();
        let transcribe_called = std::cell::Cell::new(false);

        finish_transcription_job(
            recording,
            None,
            false,
            |_, _| {
                transcribe_called.set(true);
                Err(anyhow!("transcribe must not be called without an API key"))
            },
            &tx,
        );

        let messages: Vec<AppMessage> = rx.try_iter().collect();
        assert!(
            !messages.iter().any(|message| matches!(
                message,
                AppMessage::Stage(stage) if stage.contains("Groq API へ送信します")
            )),
            "a job without an API key must not report the send stage: {messages:?}"
        );
        assert!(
            matches!(
                messages.last(),
                Some(AppMessage::JobFinished(Err(error))) if error.contains("GROQ_API_KEY")
            ),
            "a job without an API key must fail with the missing-key error: {messages:?}"
        );
        assert!(!path.exists(), "failed job must remove temporary audio");
        assert!(
            !transcribe_called.get(),
            "transcribe must not be called without an API key"
        );
    }

    #[test]
    fn failed_transcription_keeps_temporary_audio_when_requested() {
        let path = temp_audio_path("keep-failure");
        let recording = sample_recording(&path);
        let (tx, _rx) = unbounded();

        finish_transcription_job(
            recording,
            Some(test_transcriber_config()),
            true,
            |_, _| Err(anyhow!("mock transcription failure")),
            &tx,
        );

        assert!(path.exists(), "keep_audio=true must retain the file");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn successful_transcription_removes_temporary_audio_and_returns_job() {
        let path = temp_audio_path("cleanup-success");
        let recording = sample_recording(&path);
        let (tx, rx) = unbounded();

        finish_transcription_job(
            recording,
            Some(test_transcriber_config()),
            false,
            |_, _| {
                Ok(TranscriptionResult {
                    text: "テスト".to_string(),
                    request_id: Some("req_test".to_string()),
                    raw_response: None,
                    elapsed: Duration::from_millis(5),
                })
            },
            &tx,
        );

        assert!(!path.exists(), "successful job must remove temporary audio");
        let messages: Vec<AppMessage> = rx.try_iter().collect();
        let completed = messages
            .iter()
            .find_map(|message| match message {
                AppMessage::JobFinished(Ok(job)) => Some(job),
                _ => None,
            })
            .expect("successful job must be reported");
        assert_eq!(completed.transcript.text, "テスト");
        assert_eq!(completed.transcript.request_id.as_deref(), Some("req_test"));
    }

    /// 本番と同じ `run_transcription_worker` を別スレッドで実行し、
    /// スレッドの終了結果と送信されたメッセージを返す。
    fn run_guarded_worker<F>(
        label: &str,
        transcribe: F,
    ) -> (std::thread::Result<()>, Vec<AppMessage>)
    where
        F: FnOnce(&TranscriberConfig, &EncodedAudio) -> anyhow::Result<TranscriptionResult>
            + Send
            + 'static,
    {
        let path = temp_audio_path(label);
        let (tx, rx) = unbounded();
        let worker_path = path.clone();
        let outcome = std::thread::spawn(move || {
            run_transcription_worker(
                sample_recording(&worker_path),
                Some(test_transcriber_config()),
                false,
                transcribe,
                tx,
            );
        })
        .join();
        let _ = fs::remove_file(&path);
        (outcome, rx.try_iter().collect())
    }

    #[test]
    fn abort_guard_reports_when_worker_panics() {
        let (outcome, messages) =
            run_guarded_worker("abort-panic", |_, _| panic!("mock worker panic"));

        let payload = outcome.expect_err("worker must panic");
        assert_eq!(
            payload.downcast_ref::<&str>(),
            Some(&"mock worker panic"),
            "the panic must come from the mock transcriber"
        );
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, AppMessage::JobFinished(_))),
            "a panicked worker must not report JobFinished"
        );
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, AppMessage::JobAborted)),
            "a panicked worker must report JobAborted"
        );
    }

    #[test]
    fn abort_guard_is_silent_when_job_finishes() {
        let (outcome, messages) = run_guarded_worker("abort-silent", |_, _| {
            Ok(TranscriptionResult {
                text: "テスト".to_string(),
                request_id: None,
                raw_response: None,
                elapsed: Duration::from_millis(5),
            })
        });

        assert!(outcome.is_ok(), "a finished worker must not panic");
        assert!(
            messages
                .iter()
                .any(|message| matches!(message, AppMessage::JobFinished(Ok(_)))),
            "a finished worker must report JobFinished(Ok)"
        );
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, AppMessage::JobAborted)),
            "a finished worker must not report JobAborted"
        );
    }

    #[test]
    fn in_flight_jobs_starts_inactive() {
        assert!(!InFlightJobs::default().is_active());
    }

    #[test]
    fn in_flight_jobs_stays_active_until_all_jobs_finish() {
        let mut jobs = InFlightJobs::default();
        jobs.start();
        jobs.start();
        assert!(jobs.is_active());

        jobs.finish();
        assert!(jobs.is_active(), "one job is still in flight");

        jobs.finish();
        assert!(!jobs.is_active());
    }

    #[test]
    fn in_flight_jobs_finish_without_start_does_not_underflow() {
        let mut jobs = InFlightJobs::default();
        jobs.finish();
        assert!(!jobs.is_active());

        jobs.start();
        assert!(jobs.is_active());
        jobs.finish();
        assert!(!jobs.is_active());
    }

    #[test]
    fn recording_gate_blocks_start_while_transcribing() {
        let mut jobs = InFlightJobs::default();
        jobs.start();
        assert_eq!(
            can_start_recording(false, &jobs),
            Err("転写処理中のため録音を開始できません（完了後にもう一度押してください）。")
        );
    }

    #[test]
    fn recording_gate_blocks_start_while_recording() {
        let jobs = InFlightJobs::default();
        assert_eq!(can_start_recording(true, &jobs), Err("すでに録音中です。"));
    }

    #[test]
    fn recording_gate_allows_start_after_all_jobs_finish() {
        let mut jobs = InFlightJobs::default();
        assert_eq!(can_start_recording(false, &jobs), Ok(()));

        jobs.start();
        jobs.start();
        jobs.finish();
        assert!(
            can_start_recording(false, &jobs).is_err(),
            "one job is still in flight"
        );

        jobs.finish();
        assert_eq!(can_start_recording(false, &jobs), Ok(()));
    }

    fn guard_with_pending_copy() -> CopyGuard {
        let mut guard = CopyGuard::default();
        assert_eq!(guard.request_copy(true), CopyRequestDecision::Defer);
        guard
    }

    #[test]
    fn job_aborted_effects_unblock_recording_and_show_error() {
        let mut jobs = InFlightJobs::default();
        jobs.start();
        let mut guard = guard_with_pending_copy();
        assert!(can_start_recording(false, &jobs).is_err());

        let effects = apply_job_aborted(&mut jobs, &mut guard);

        // 録音を再開でき、画面は Processing のままにならずエラーを示す (RC-2)。
        assert_eq!(can_start_recording(false, &jobs), Ok(()));
        assert!(
            matches!(&effects.status, UiStatus::Error(message) if message == "転写処理が異常終了しました。"),
            "{:?}",
            effects.status
        );
        assert!(!guard.is_pending(), "the reserved copy must be cancelled");
        assert_eq!(effects.logs.len(), 2, "{:?}", effects.logs);
        assert!(effects.logs[0].contains("異常終了"), "{}", effects.logs[0]);
        assert!(
            effects.logs[1].contains("予約していたコピーを取り消しました"),
            "{}",
            effects.logs[1]
        );
    }

    #[test]
    fn job_aborted_effects_without_pending_copy_logs_only_abort() {
        let mut jobs = InFlightJobs::default();
        jobs.start();
        let mut guard = CopyGuard::default();

        let effects = apply_job_aborted(&mut jobs, &mut guard);

        assert_eq!(effects.logs.len(), 1, "{:?}", effects.logs);
        assert!(effects.logs[0].contains("異常終了"), "{}", effects.logs[0]);
        assert!(matches!(effects.status, UiStatus::Error(_)));
        assert!(!jobs.is_active());
    }
}
