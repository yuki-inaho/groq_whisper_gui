use crate::config::{EncoderFormat, GpuOffloadMode, Mp3EncoderBackend};
use anyhow::{anyhow, bail, Context, Result};
use chrono::Local;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};

#[derive(Debug, Clone)]
pub struct EncoderSettings {
    pub format: EncoderFormat,
    pub mp3_encoder: Mp3EncoderBackend,
    pub ffmpeg_path: String,
    pub ffmpeg_extra_args: Vec<String>,
    pub lame_path: String,
    pub gpu_offload: GpuOffloadMode,
    pub temp_dir: PathBuf,
    pub bitrate_kbps: u32,
    pub output_sample_rate: u32,
    pub output_channels: u16,
    pub keep_audio: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioInputSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Debug, Clone)]
pub struct EncodedAudio {
    pub path: PathBuf,
    pub format: EncoderFormat,
    pub file_name: String,
    pub byte_len: u64,
}

impl EncodedAudio {
    /// エンコーダが書き終えた出力ファイルから `EncodedAudio` を構築する。
    /// ファイル名を得られない場合は、既定名で補わず明示エラーにする (暗黙 fallback 禁止)。
    fn from_output(path: &Path, format: EncoderFormat) -> Result<Self> {
        let metadata =
            fs::metadata(path).with_context(|| format!("failed to inspect {}", path.display()))?;
        let file_name = path
            .file_name()
            .with_context(|| format!("encoded output path has no file name: {}", path.display()))?
            .to_string_lossy()
            .to_string();

        Ok(Self {
            path: path.to_path_buf(),
            format,
            file_name,
            byte_len: metadata.len(),
        })
    }

    /// `format` から一貫して導出される MIME type。
    /// `EncoderFormat::mime()` を薄くラップしており、`mime` 文字列を
    /// 別フィールドとして保持する冗長性 (DRY 違反) を避ける目的。
    pub fn mime(&self) -> &'static str {
        self.format.mime()
    }
}

pub trait StreamingEncoder: Send {
    fn write_samples(&mut self, samples: &[i16]) -> Result<()>;
    fn finish(self: Box<Self>) -> Result<EncodedAudio>;
}

pub fn create_encoder(
    settings: &EncoderSettings,
    input_spec: AudioInputSpec,
) -> Result<Box<dyn StreamingEncoder>> {
    fs::create_dir_all(&settings.temp_dir).with_context(|| {
        format!(
            "failed to create temp audio directory: {}",
            settings.temp_dir.display()
        )
    })?;

    let output_path = next_output_path(&settings.temp_dir, settings.format.extension());
    let inner: Box<dyn StreamingEncoder> = match settings.format {
        EncoderFormat::Mp3 => match settings.mp3_encoder {
            Mp3EncoderBackend::Ffmpeg => Box::new(FfmpegMp3Encoder::new(
                settings,
                input_spec,
                output_path.clone(),
            )?),
            Mp3EncoderBackend::Lame => Box::new(LameMp3Encoder::new(
                settings,
                input_spec,
                output_path.clone(),
            )?),
        },
        EncoderFormat::Wav => Box::new(WavEncoder::new(settings, input_spec, output_path.clone())?),
    };

    Ok(Box::new(CleanupOnFailureEncoder {
        inner: Some(inner),
        output_path,
        keep_audio: settings.keep_audio,
        completed: false,
    }))
}

/// `write_samples` / `finish` の失敗時に、バックエンドが書きかけの出力を
/// 残さないための共通ラッパー。`keep_audio=false` の場合だけ削除する。
///
/// 各バックエンドへ同じ Drop 実装を複製せず、1 箇所で所有権を管理する。
/// `finish` 成功時だけ `completed` を立てるため、途中エラーや早期 return でも
/// Drop が cleanup を実行する。
struct CleanupOnFailureEncoder {
    inner: Option<Box<dyn StreamingEncoder>>,
    output_path: PathBuf,
    keep_audio: bool,
    completed: bool,
}

impl StreamingEncoder for CleanupOnFailureEncoder {
    fn write_samples(&mut self, samples: &[i16]) -> Result<()> {
        self.inner
            .as_mut()
            .context("encoder is already consumed")?
            .write_samples(samples)
    }

    fn finish(mut self: Box<Self>) -> Result<EncodedAudio> {
        let inner = self.inner.take().context("encoder is already consumed")?;
        let audio = inner.finish()?;
        self.completed = true;
        Ok(audio)
    }
}

impl Drop for CleanupOnFailureEncoder {
    fn drop(&mut self) {
        // ファイルハンドルや子プロセスを先に解放してから削除する。
        drop(self.inner.take());

        if self.completed || self.keep_audio {
            return;
        }

        if let Err(error) = fs::remove_file(&self.output_path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "failed to remove partial audio {}: {error}",
                    self.output_path.display()
                );
            }
        }
    }
}

/// i16 サンプル列をリトルエンディアン生バイト列に詰め直す。
/// ffmpeg / lame の raw PCM stdin 書き込みで共通に利用する DRY ヘルパー。
fn i16_samples_to_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

fn lame_sample_rate_arg(sample_rate_hz: u32) -> String {
    let khz_integer = sample_rate_hz / 1000;
    let khz_fraction = sample_rate_hz % 1000;

    if khz_fraction == 0 {
        return khz_integer.to_string();
    }

    let mut fraction = format!("{khz_fraction:03}");
    while fraction.ends_with('0') {
        fraction.pop();
    }
    format!("{khz_integer}.{fraction}")
}

fn next_output_path(temp_dir: &Path, extension: &str) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d_%H%M%S_%3f");
    temp_dir.join(format!("capture_{stamp}.{extension}"))
}

/// ffmpeg / lame のように、raw PCM を子プロセスの stdin へ流して MP3 を書き出させる
/// エンコーダの共通部分 (起動・stdin 書き込み・終了待ち・出力検査)。
///
/// ツール固有なのはコマンド構築と、失敗時の stderr をエラーへ変換する関数だけ。
/// 失敗を別のツールへ暗黙に切り替えることはしない。
struct PipedProcessEncoder {
    tool: &'static str,
    output_path: PathBuf,
    child: Child,
    stdin: Option<ChildStdin>,
}

impl PipedProcessEncoder {
    /// `command` (引数は構築済み) の stdin を pipe、stdout を捨て、stderr を pipe にして起動する。
    /// `launch_hint` は起動失敗時に `failed to launch <tool>.` へ続ける案内文。
    fn spawn(
        tool: &'static str,
        mut command: Command,
        output_path: PathBuf,
        launch_hint: &str,
    ) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());

        let mut child = command
            .spawn()
            .with_context(|| format!("failed to launch {tool}. {launch_hint}"))?;

        let stdin = child
            .stdin
            .take()
            .with_context(|| format!("failed to open {tool} stdin"))?;

        Ok(Self {
            tool,
            output_path,
            child,
            stdin: Some(stdin),
        })
    }

    fn write_samples(&mut self, samples: &[i16]) -> Result<()> {
        let tool = self.tool;
        let stdin = self
            .stdin
            .as_mut()
            .with_context(|| format!("{tool} stdin is already closed"))?;
        stdin.write_all(&i16_samples_to_le_bytes(samples))?;
        Ok(())
    }

    /// stdin を閉じて子プロセスの終了を待つ。失敗時は stderr を `map_failure` で
    /// ツール固有のエラーへ変換し、成功時は出力ファイルを検査して返す。
    fn finish(mut self, map_failure: fn(&str) -> anyhow::Error) -> Result<EncodedAudio> {
        if let Some(mut stdin) = self.stdin.take() {
            stdin.flush().ok();
            drop(stdin);
        }

        let output = self.child.wait_with_output()?;
        if !output.status.success() {
            return Err(map_failure(&String::from_utf8_lossy(&output.stderr)));
        }

        EncodedAudio::from_output(&self.output_path, EncoderFormat::Mp3)
    }
}

struct FfmpegMp3Encoder {
    piped: PipedProcessEncoder,
}

impl FfmpegMp3Encoder {
    fn new(
        settings: &EncoderSettings,
        input_spec: AudioInputSpec,
        output_path: PathBuf,
    ) -> Result<Self> {
        let mut command = Command::new(&settings.ffmpeg_path);
        command
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-f")
            .arg("s16le")
            .arg("-ar")
            .arg(input_spec.sample_rate.to_string())
            .arg("-ac")
            .arg(input_spec.channels.to_string())
            .arg("-i")
            .arg("pipe:0")
            .arg("-vn")
            .arg("-ac")
            .arg(settings.output_channels.to_string())
            .arg("-ar")
            .arg(settings.output_sample_rate.to_string())
            .arg("-codec:a")
            .arg("libmp3lame")
            .arg("-b:a")
            .arg(format!("{}k", settings.bitrate_kbps))
            .arg("-write_xing")
            .arg("0");

        // 注記:
        // 音声専用 MP3 パイプラインに対して GPU オフロードで実効的な速度改善を
        // 得られるケースは限定的です。そのためここでは安全なデフォルトのみを採用し、
        // ベンダー依存の調整は --ffmpeg-extra-arg で明示的に渡す拡張点として残します
        // (現在 `settings.gpu_offload` はここでは参照せず、UI / ログ表示でのみ使用)。
        let _ = settings.gpu_offload;

        for arg in &settings.ffmpeg_extra_args {
            command.arg(arg);
        }

        command.arg("-y").arg(&output_path);

        let launch_hint = format!(
            "Ensure '{}' is installed and available in PATH",
            settings.ffmpeg_path
        );
        Ok(Self {
            piped: PipedProcessEncoder::spawn("ffmpeg", command, output_path, &launch_hint)?,
        })
    }
}

impl StreamingEncoder for FfmpegMp3Encoder {
    fn write_samples(&mut self, samples: &[i16]) -> Result<()> {
        self.piped.write_samples(samples)
    }

    fn finish(self: Box<Self>) -> Result<EncodedAudio> {
        self.piped.finish(ffmpeg_failure)
    }
}

/// ffmpeg が失敗終了したときの stderr をエラーへ変換する。
fn ffmpeg_failure(stderr: &str) -> anyhow::Error {
    // 手順 15: libmp3lame が組み込まれていない ffmpeg ビルドを使うと
    // `Unknown encoder 'libmp3lame'` で失敗する。この失敗は暗黙 fallback
    // させず、明示的に ffmpeg バックエンドの libmp3lame 非対応として
    // bubble up する (--mp3-encoder lame への切替はユーザーの明示選択で行う)。
    if stderr.contains("Unknown encoder 'libmp3lame'") {
        return anyhow!(
            "ffmpeg does not support libmp3lame (--mp3-encoder ffmpeg) on this system: {}. \
             Re-run with --mp3-encoder lame to use the stand-alone lame binary instead.",
            stderr.trim()
        );
    }
    anyhow!("ffmpeg failed during mp3 encoding: {}", stderr)
}

/// `lame` コマンドへ raw PCM を stdin pipe し、16 kHz / mono / 48 kbps MP3 を
/// 生成するストリーミングエンコーダ。暗黙 fallback 禁止: ffmpeg backend とは
/// 完全に独立し、ユーザーが `--mp3-encoder lame` を明示選択したときのみ使われる。
struct LameMp3Encoder {
    piped: PipedProcessEncoder,
}

impl LameMp3Encoder {
    fn new(
        settings: &EncoderSettings,
        input_spec: AudioInputSpec,
        output_path: PathBuf,
    ) -> Result<Self> {
        if input_spec.sample_rate == 0 {
            bail!("LameMp3Encoder requires a non-zero input sample rate");
        }

        let mode_arg: &str = match input_spec.channels {
            1 => "m", // mono
            2 => "m", // stereo を mono にダウンミックス (-a と併用)
            other => bail!(
                "LameMp3Encoder supports only 1 or 2 channel input, got {other} channels. \
                 Re-run with --mp3-encoder ffmpeg or configure the input device to mono/stereo."
            ),
        };

        let input_khz = lame_sample_rate_arg(input_spec.sample_rate);
        let output_khz = lame_sample_rate_arg(settings.output_sample_rate);

        let mut command = Command::new(&settings.lame_path);
        command
            .arg("--quiet")
            .arg("-r")
            .arg("-s")
            .arg(input_khz)
            .arg("--signed")
            .arg("--little-endian")
            .arg("--resample")
            .arg(output_khz)
            .arg("-m")
            .arg(mode_arg);

        if input_spec.channels == 2 {
            // stereo 入力を mono に集約するオプション (lame 3.100: -a)
            command.arg("-a");
        }

        command
            .arg("-b")
            .arg(settings.bitrate_kbps.to_string())
            .arg("-")
            .arg(&output_path);

        let launch_hint = format!(
            "Ensure '{}' is installed and executable. \
             Override the path with --lame-path or GROQ_LAME_PATH.",
            settings.lame_path
        );
        Ok(Self {
            piped: PipedProcessEncoder::spawn("lame", command, output_path, &launch_hint)?,
        })
    }
}

impl StreamingEncoder for LameMp3Encoder {
    fn write_samples(&mut self, samples: &[i16]) -> Result<()> {
        self.piped.write_samples(samples)
    }

    fn finish(self: Box<Self>) -> Result<EncodedAudio> {
        self.piped.finish(lame_failure)
    }
}

/// lame が失敗終了したときの stderr をエラーへ変換する。
fn lame_failure(stderr: &str) -> anyhow::Error {
    anyhow!("lame failed during mp3 encoding: {}", stderr)
}

struct WavEncoder {
    output_path: PathBuf,
    writer: hound::WavWriter<BufWriter<File>>,
}

impl WavEncoder {
    fn new(
        _settings: &EncoderSettings,
        input_spec: AudioInputSpec,
        output_path: PathBuf,
    ) -> Result<Self> {
        let spec = hound::WavSpec {
            channels: input_spec.channels,
            sample_rate: input_spec.sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };

        let writer = hound::WavWriter::create(&output_path, spec)
            .with_context(|| format!("failed to create {}", output_path.display()))?;

        Ok(Self {
            output_path,
            writer,
        })
    }
}

impl StreamingEncoder for WavEncoder {
    fn write_samples(&mut self, samples: &[i16]) -> Result<()> {
        for sample in samples {
            self.writer.write_sample(*sample)?;
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<EncodedAudio> {
        let this = *self;
        this.writer.finalize()?;

        EncodedAudio::from_output(&this.output_path, EncoderFormat::Wav)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn ffmpeg_bin() -> String {
        std::env::var("GROQ_FFMPEG_PATH").unwrap_or_else(|_| "ffmpeg".to_string())
    }

    fn ffprobe_bin() -> String {
        std::env::var("GROQ_FFPROBE_PATH").unwrap_or_else(|_| "ffprobe".to_string())
    }

    fn lame_bin() -> String {
        std::env::var("GROQ_LAME_PATH").unwrap_or_else(|_| "lame".to_string())
    }

    #[test]
    fn creates_unique_mp3_path_in_temp_dir() {
        let dir = std::env::temp_dir().join("groq-whisper-tests");
        let path = next_output_path(&dir, "mp3");
        assert_eq!(path.extension().unwrap().to_string_lossy(), "mp3");
    }

    #[test]
    fn lame_sample_rate_arg_keeps_common_device_rates() {
        assert_eq!(lame_sample_rate_arg(16_000), "16");
        assert_eq!(lame_sample_rate_arg(44_100), "44.1");
        assert_eq!(lame_sample_rate_arg(22_050), "22.05");
        assert_eq!(lame_sample_rate_arg(11_025), "11.025");
        assert_eq!(lame_sample_rate_arg(48_000), "48");
    }

    fn assert_valid_mp3(path: &Path) {
        let probe = Command::new(ffprobe_bin())
            .arg("-v")
            .arg("error")
            .arg("-of")
            .arg("json")
            .arg("-show_entries")
            .arg("stream=codec_name,sample_rate,channels,bit_rate")
            .arg(path)
            .output()
            .expect("ffprobe must be executable");
        assert!(
            probe.status.success(),
            "ffprobe failed: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let stdout = String::from_utf8(probe.stdout).expect("ffprobe stdout utf-8");
        assert!(
            stdout.contains("\"codec_name\": \"mp3\""),
            "expected codec_name=mp3, got: {stdout}"
        );
        assert!(
            stdout.contains("\"sample_rate\": \"16000\""),
            "expected sample_rate=16000, got: {stdout}"
        );
        assert!(
            stdout.contains("\"channels\": 1"),
            "expected channels=1, got: {stdout}"
        );
        let has_bitrate =
            (46_000..=52_000).any(|target| stdout.contains(&format!("\"bit_rate\": \"{target}\"")));
        assert!(has_bitrate, "expected bit_rate near 48000, got: {stdout}");
    }

    struct FailingEncoder {
        fail_on_write: bool,
    }

    impl StreamingEncoder for FailingEncoder {
        fn write_samples(&mut self, _samples: &[i16]) -> Result<()> {
            if self.fail_on_write {
                return Err(anyhow::anyhow!("mock write failure"));
            }
            Ok(())
        }

        fn finish(self: Box<Self>) -> Result<EncodedAudio> {
            Err(anyhow::anyhow!("mock finish failure"))
        }
    }

    fn managed_failing_encoder(
        path: &Path,
        keep_audio: bool,
        fail_on_write: bool,
    ) -> Box<dyn StreamingEncoder> {
        fs::write(path, b"partial audio").expect("write partial output");
        Box::new(CleanupOnFailureEncoder {
            inner: Some(Box::new(FailingEncoder { fail_on_write })),
            output_path: path.to_path_buf(),
            keep_audio,
            completed: false,
        })
    }

    #[test]
    fn finish_failure_removes_partial_output_when_not_kept() {
        let path = std::env::temp_dir().join(format!(
            "groq-whisper-partial-finish-{}-{}.mp3",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let encoder = managed_failing_encoder(&path, false, false);

        let error = encoder.finish().expect_err("finish failure must propagate");

        assert!(error.to_string().contains("mock finish failure"));
        assert!(!path.exists(), "partial output must be removed");
    }

    #[test]
    fn write_failure_removes_partial_output_when_not_kept() {
        let path = std::env::temp_dir().join(format!(
            "groq-whisper-partial-write-{}-{}.mp3",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let mut encoder = managed_failing_encoder(&path, false, true);

        assert!(encoder.write_samples(&[0_i16; 16]).is_err());
        drop(encoder);

        assert!(!path.exists(), "partial output must be removed");
    }

    #[test]
    fn failure_keeps_partial_output_when_requested() {
        let path = std::env::temp_dir().join(format!(
            "groq-whisper-partial-keep-{}-{}.mp3",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let encoder = managed_failing_encoder(&path, true, false);

        assert!(encoder.finish().is_err());
        assert!(
            path.exists(),
            "keep_audio=true must retain the partial output"
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn encoded_audio_from_output_reads_size_and_name() {
        let scratch = ScratchDir::new("from-output");
        let path = scratch.0.join("sample.wav");
        fs::write(&path, b"12345").expect("write sample output");

        let audio = EncodedAudio::from_output(&path, EncoderFormat::Wav)
            .expect("existing output must be described");

        assert_eq!(audio.path, path);
        assert_eq!(audio.format, EncoderFormat::Wav);
        assert_eq!(audio.file_name, "sample.wav");
        assert_eq!(audio.byte_len, 5);
    }

    #[test]
    fn encoded_audio_from_output_rejects_path_without_file_name() {
        // `/` は存在するがファイル名を持たない。既定名で置き換えず明示エラーにする。
        let error = EncodedAudio::from_output(Path::new("/"), EncoderFormat::Mp3)
            .expect_err("a path without file name must be rejected");

        let message = error.to_string();
        assert!(
            message.contains("has no file name") && message.contains('/'),
            "unexpected message: {message}"
        );
    }

    #[test]
    fn encoded_audio_from_output_reports_missing_file() {
        let scratch = ScratchDir::new("from-output-missing");
        let path = scratch.0.join("missing.mp3");

        let error = EncodedAudio::from_output(&path, EncoderFormat::Mp3)
            .expect_err("a missing output must be reported");

        assert_eq!(
            error.to_string(),
            format!("failed to inspect {}", path.display())
        );
    }

    // ---- 特性化テスト (Block 4 / 手順 20 の前に、ffmpeg / lame の外部契約を固定する) ----
    //
    // 偽ツール `tests/support/fake_piped_tool.sh` を ffmpeg / lame の代わりに起動し、
    // 実際に子プロセスへ渡った引数列・成功時のメタデータ・失敗時のエラー文言を観測する。
    // 実機の ffmpeg / lame には依存しない (ignored ではない)。

    /// 偽ツールのパス。実行権限が無ければ、原因が分かるメッセージで明示的に失敗する
    /// (チェックアウト方法によっては実行ビットが失われ、起動時の "Permission denied" だけでは
    /// 原因が分かりにくいため)。
    fn fake_piped_tool() -> String {
        let path = format!(
            "{}/tests/support/fake_piped_tool.sh",
            env!("CARGO_MANIFEST_DIR")
        );
        require_executable(Path::new(&path));
        path
    }

    fn require_executable(path: &Path) {
        let mode = fs::metadata(path)
            .unwrap_or_else(|error| panic!("偽ツールを参照できない: {}: {error}", path.display()))
            .permissions()
            .mode();
        assert!(
            mode & 0o111 != 0,
            "偽ツールに実行権限がない: {} (mode {:o})。chmod +x するか、git の実行ビット (100755) を確認する",
            path.display(),
            mode & 0o7777
        );
    }

    #[test]
    fn require_executable_rejects_file_without_execute_bit() {
        let scratch = ScratchDir::new("exec-bit-missing");
        let path = scratch.0.join("tool.sh");
        fs::write(&path, "#!/bin/sh\n").expect("write tool");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("chmod 644");

        let result = std::panic::catch_unwind(|| require_executable(&path));

        let payload = result.expect_err("a file without execute bit must be rejected");
        let message = payload
            .downcast_ref::<String>()
            .cloned()
            .unwrap_or_default();
        assert!(
            message.contains("偽ツールに実行権限がない"),
            "unexpected panic message: {message}"
        );
    }

    #[test]
    fn require_executable_accepts_executable_file() {
        let scratch = ScratchDir::new("exec-bit-present");
        let path = scratch.0.join("tool.sh");
        fs::write(&path, "#!/bin/sh\n").expect("write tool");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod 755");

        require_executable(&path);
    }

    /// 偽ツールの出力・引数記録・モード指定ファイルを置く一時ディレクトリ。Drop で削除する。
    struct ScratchDir(PathBuf);

    impl ScratchDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "groq-whisper-encoder-{label}-{}-{}",
                std::process::id(),
                chrono::Local::now()
                    .timestamp_nanos_opt()
                    .unwrap_or_default()
            ));
            fs::create_dir_all(&path).expect("create scratch dir");
            Self(path)
        }

        fn output_path(&self) -> PathBuf {
            self.0.join("out.mp3")
        }

        fn set_mode(&self, mode: &str) {
            fs::write(self.0.join("out.mp3.mode"), mode).expect("write fake tool mode");
        }

        fn recorded_args(&self) -> Vec<String> {
            fs::read_to_string(self.0.join("out.mp3.args"))
                .expect("fake tool must record its arguments")
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// 入力・出力の各値がすべて異なる設定。引数の取り違えを検出できるようにする。
    fn distinct_value_settings(tool_path: &str, scratch: &ScratchDir) -> EncoderSettings {
        EncoderSettings {
            format: EncoderFormat::Mp3,
            mp3_encoder: Mp3EncoderBackend::Ffmpeg,
            ffmpeg_path: tool_path.to_string(),
            ffmpeg_extra_args: vec!["-af".to_string(), "volume=2".to_string()],
            lame_path: tool_path.to_string(),
            gpu_offload: GpuOffloadMode::Off,
            temp_dir: scratch.0.clone(),
            bitrate_kbps: 64,
            output_sample_rate: 22_050,
            output_channels: 1,
            keep_audio: false,
        }
    }

    fn write_and_finish(mut encoder: Box<dyn StreamingEncoder>) -> Result<EncodedAudio> {
        encoder.write_samples(&[0_i16; 64]).expect("write samples");
        encoder.finish()
    }

    fn assert_fake_tool_output(encoded: &EncodedAudio, scratch: &ScratchDir) {
        assert_eq!(encoded.path, scratch.output_path());
        assert_eq!(encoded.format, EncoderFormat::Mp3);
        assert_eq!(encoded.file_name, "out.mp3");
        assert_eq!(encoded.byte_len, 10, "fake tool writes 10 bytes");
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn ffmpeg_encoder_passes_expected_arguments_to_the_process() {
        let scratch = ScratchDir::new("ffmpeg-args");
        let settings = distinct_value_settings(&fake_piped_tool(), &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 44_100,
            channels: 2,
        };
        let output_path = scratch.output_path();

        let encoder = FfmpegMp3Encoder::new(&settings, input_spec, output_path.clone())
            .expect("spawn fake ffmpeg");
        let encoded = write_and_finish(Box::new(encoder)).expect("fake ffmpeg succeeds");

        assert_fake_tool_output(&encoded, &scratch);
        let mut expected = strings(&[
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-i",
            "pipe:0",
            "-vn",
            "-ac",
            "1",
            "-ar",
            "22050",
            "-codec:a",
            "libmp3lame",
            "-b:a",
            "64k",
            "-write_xing",
            "0",
            "-af",
            "volume=2",
            "-y",
        ]);
        expected.push(output_path.to_string_lossy().to_string());
        assert_eq!(scratch.recorded_args(), expected);
    }

    #[test]
    fn lame_encoder_passes_expected_arguments_for_mono_input() {
        let scratch = ScratchDir::new("lame-args-mono");
        let settings = distinct_value_settings(&fake_piped_tool(), &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 16_000,
            channels: 1,
        };
        let output_path = scratch.output_path();

        let encoder = LameMp3Encoder::new(&settings, input_spec, output_path.clone())
            .expect("spawn fake lame");
        let encoded = write_and_finish(Box::new(encoder)).expect("fake lame succeeds");

        assert_fake_tool_output(&encoded, &scratch);
        let mut expected = strings(&[
            "--quiet",
            "-r",
            "-s",
            "16",
            "--signed",
            "--little-endian",
            "--resample",
            "22.05",
            "-m",
            "m",
            "-b",
            "64",
            "-",
        ]);
        expected.push(output_path.to_string_lossy().to_string());
        assert_eq!(scratch.recorded_args(), expected);
    }

    #[test]
    fn lame_encoder_passes_expected_arguments_for_stereo_input() {
        let scratch = ScratchDir::new("lame-args-stereo");
        let settings = distinct_value_settings(&fake_piped_tool(), &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 44_100,
            channels: 2,
        };
        let output_path = scratch.output_path();

        let encoder = LameMp3Encoder::new(&settings, input_spec, output_path.clone())
            .expect("spawn fake lame");
        let encoded = write_and_finish(Box::new(encoder)).expect("fake lame succeeds");

        assert_fake_tool_output(&encoded, &scratch);
        let mut expected = strings(&[
            "--quiet",
            "-r",
            "-s",
            "44.1",
            "--signed",
            "--little-endian",
            "--resample",
            "22.05",
            "-m",
            "m",
            "-a",
            "-b",
            "64",
            "-",
        ]);
        expected.push(output_path.to_string_lossy().to_string());
        assert_eq!(scratch.recorded_args(), expected);
    }

    #[test]
    fn ffmpeg_encoder_reports_libmp3lame_unsupported_message() {
        let scratch = ScratchDir::new("ffmpeg-no-libmp3lame");
        scratch.set_mode("unknown_libmp3lame");
        let settings = distinct_value_settings(&fake_piped_tool(), &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        let encoder = FfmpegMp3Encoder::new(&settings, input_spec, scratch.output_path())
            .expect("spawn fake ffmpeg");
        let error = write_and_finish(Box::new(encoder)).expect_err("fake ffmpeg must fail");

        assert_eq!(
            error.to_string(),
            "ffmpeg does not support libmp3lame (--mp3-encoder ffmpeg) on this system: \
             Unknown encoder 'libmp3lame'. \
             Re-run with --mp3-encoder lame to use the stand-alone lame binary instead."
        );
    }

    #[test]
    fn ffmpeg_encoder_reports_untrimmed_stderr_on_generic_failure() {
        let scratch = ScratchDir::new("ffmpeg-fail");
        scratch.set_mode("fail");
        let settings = distinct_value_settings(&fake_piped_tool(), &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        let encoder = FfmpegMp3Encoder::new(&settings, input_spec, scratch.output_path())
            .expect("spawn fake ffmpeg");
        let error = write_and_finish(Box::new(encoder)).expect_err("fake ffmpeg must fail");

        // stderr は trim せずそのまま埋め込まれる (末尾の改行を含む)。
        assert_eq!(
            error.to_string(),
            "ffmpeg failed during mp3 encoding: fake tool failure\n"
        );
    }

    #[test]
    fn lame_encoder_reports_untrimmed_stderr_on_failure() {
        let scratch = ScratchDir::new("lame-fail");
        scratch.set_mode("fail");
        let settings = distinct_value_settings(&fake_piped_tool(), &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        let encoder = LameMp3Encoder::new(&settings, input_spec, scratch.output_path())
            .expect("spawn fake lame");
        let error = write_and_finish(Box::new(encoder)).expect_err("fake lame must fail");

        assert_eq!(
            error.to_string(),
            "lame failed during mp3 encoding: fake tool failure\n"
        );
    }

    #[test]
    fn ffmpeg_encoder_launch_failure_names_the_configured_path() {
        let scratch = ScratchDir::new("ffmpeg-launch");
        let settings = distinct_value_settings("/nonexistent/gwg-ffmpeg", &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        let error = FfmpegMp3Encoder::new(&settings, input_spec, scratch.output_path())
            .err()
            .expect("launching a missing ffmpeg must fail");

        assert_eq!(
            error.to_string(),
            "failed to launch ffmpeg. Ensure '/nonexistent/gwg-ffmpeg' is installed and available in PATH"
        );
    }

    #[test]
    fn lame_encoder_launch_failure_names_the_configured_path() {
        let scratch = ScratchDir::new("lame-launch");
        let settings = distinct_value_settings("/nonexistent/gwg-lame", &scratch);
        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        let error = LameMp3Encoder::new(&settings, input_spec, scratch.output_path())
            .err()
            .expect("launching a missing lame must fail");

        assert_eq!(
            error.to_string(),
            "failed to launch lame. Ensure '/nonexistent/gwg-lame' is installed and executable. \
             Override the path with --lame-path or GROQ_LAME_PATH."
        );
    }

    /// 16 kHz / mono / 48 kbps MP3 を生成する想定の raw PCM を、
    /// 実機の `/usr/bin/lame` に pipe して `ffprobe` で検証する。
    ///
    /// `#[ignore]` 理由: 実行時に `lame` と `ffprobe` を
    /// 必要とするため、普通の `cargo test` では skip し、手順 22
    /// (smoke-encode) と同じタイミングで `cargo test -- --ignored` から
    /// 実行する。CI 環境に lame/ffprobe が無い場合は明示的 fail させる。
    #[test]
    #[ignore]
    fn streaming_lame_encoder_writes_valid_mp3() {
        let temp_dir = std::env::temp_dir().join("groq-whisper-tests-lame");
        fs::create_dir_all(&temp_dir).expect("create temp dir");

        let output_path = temp_dir.join("streaming_lame_encoder_writes_valid_mp3.mp3");
        if output_path.exists() {
            fs::remove_file(&output_path).expect("clean previous output");
        }

        let settings = EncoderSettings {
            format: EncoderFormat::Mp3,
            mp3_encoder: Mp3EncoderBackend::Lame,
            ffmpeg_path: "ffmpeg".to_string(),
            ffmpeg_extra_args: Vec::new(),
            lame_path: lame_bin(),
            gpu_offload: GpuOffloadMode::Off,
            temp_dir: temp_dir.clone(),
            bitrate_kbps: 48,
            output_sample_rate: 16_000,
            output_channels: 1,
            keep_audio: false,
        };

        // 48 kHz mono を 1 秒分、440 Hz サイン波で生成する (2^15 - 1 の 25% 振幅)。
        let sample_rate = 48_000_u32;
        let input_spec = AudioInputSpec {
            sample_rate,
            channels: 1,
        };
        let mut encoder: Box<dyn StreamingEncoder> = Box::new(
            LameMp3Encoder::new(&settings, input_spec, output_path.clone())
                .expect("spawn lame. Ensure /usr/bin/lame exists."),
        );

        let total_samples = sample_rate as usize; // 1 秒分
        let amplitude = (i16::MAX as f32 * 0.25) as i16;
        let chunk = 960_usize; // 20 ms @ 48 kHz mono
        let mut phase: f32 = 0.0;
        let phase_step = std::f32::consts::TAU * 440.0 / sample_rate as f32;

        let mut written = 0_usize;
        while written < total_samples {
            let take = chunk.min(total_samples - written);
            let mut buf = Vec::with_capacity(take);
            for _ in 0..take {
                buf.push((phase.sin() * amplitude as f32) as i16);
                phase += phase_step;
            }
            encoder.write_samples(&buf).expect("write chunk");
            written += take;
        }

        let encoded = encoder.finish().expect("finish lame encoder");
        assert!(encoded.byte_len > 0, "encoded mp3 must be non-empty");
        assert_eq!(encoded.format, EncoderFormat::Mp3);
        assert!(output_path.exists(), "output file must exist");
        assert_valid_mp3(&output_path);
    }

    /// libmp3lame の有無に依存せず、ffmpeg バックエンドの契約を検証する。
    ///
    /// - libmp3lame 対応ビルド: 有効な非空 MP3 を生成する。
    /// - 非対応ビルド: libmp3lame と `--mp3-encoder lame` を含む明示的エラーを返す。
    ///
    /// どちらの場合も、lame バックエンドへ暗黙に切り替わっていないことを保証する。
    ///
    /// `#[ignore]` 理由: 実機の ffmpeg を spawn するため。`cargo test -- --ignored`
    /// または `just verify-local` で実行する。
    #[test]
    #[ignore]
    fn ffmpeg_backend_succeeds_or_reports_libmp3lame_failure_without_fallback() {
        let temp_dir = std::env::temp_dir().join("groq-whisper-tests-ffmpeg-lame");
        fs::create_dir_all(&temp_dir).expect("create temp dir");
        let output_path = temp_dir.join("ffmpeg_backend_reports_libmp3lame_failure.mp3");
        if output_path.exists() {
            fs::remove_file(&output_path).expect("clean previous output");
        }

        let settings = EncoderSettings {
            format: EncoderFormat::Mp3,
            mp3_encoder: Mp3EncoderBackend::Ffmpeg,
            ffmpeg_path: ffmpeg_bin(),
            ffmpeg_extra_args: Vec::new(),
            lame_path: lame_bin(),
            gpu_offload: GpuOffloadMode::Off,
            temp_dir,
            bitrate_kbps: 48,
            output_sample_rate: 16_000,
            output_channels: 1,
            keep_audio: false,
        };

        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        let mut encoder: Box<dyn StreamingEncoder> = Box::new(
            FfmpegMp3Encoder::new(&settings, input_spec, output_path.clone())
                .expect("spawn ffmpeg. Ensure ffmpeg is in PATH or set GROQ_FFMPEG_PATH."),
        );

        let silent: Vec<i16> = vec![0; 48_000];
        let _ = encoder.write_samples(&silent);

        match encoder.finish() {
            Ok(encoded) => {
                assert_eq!(encoded.format, EncoderFormat::Mp3);
                assert!(
                    encoded.byte_len > 0,
                    "ffmpeg success must produce a non-empty MP3"
                );
                assert!(output_path.exists(), "ffmpeg output file must exist");
                assert_valid_mp3(&output_path);
            }
            Err(err) => {
                let message = format!("{err:#}");
                assert!(
                    message.contains("libmp3lame"),
                    "expected explicit libmp3lame error, got: {message}"
                );
                assert!(
                    message.contains("--mp3-encoder lame"),
                    "expected error to suggest --mp3-encoder lame, got: {message}"
                );
            }
        }
    }

    /// 手順 15: 不正な codec 名で `FfmpegMp3Encoder` を走らせ、stderr の中身が
    /// 具体的なエラーとして伝播することを確認する (`libmp3lame` 以外の失敗経路)。
    ///
    /// `ffmpeg_extra_args` の後段に `-codec:a nonexistent_codec` を渡すことで
    /// ffmpeg 側の codec 指定を強制的に上書きし、`Unknown encoder` を意図的に
    /// 発生させる (暗黙 fallback が起きていないことを確認するための negative test)。
    ///
    /// `#[ignore]` 理由: 実機の ffmpeg を spawn するため、
    /// CI で ffmpeg が無い場合のフレーキーを避ける。手順 22 のタイミングで
    /// `cargo test -- --ignored` 経由で実行する。
    #[test]
    #[ignore]
    fn ffmpeg_backend_does_not_implicitly_fallback() {
        let temp_dir = std::env::temp_dir().join(format!(
            "groq-whisper-tests-ffmpeg-{}-{}",
            std::process::id(),
            chrono::Local::now()
                .timestamp_nanos_opt()
                .unwrap_or_default()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).expect("create temp dir");

        let settings = EncoderSettings {
            format: EncoderFormat::Mp3,
            mp3_encoder: Mp3EncoderBackend::Ffmpeg,
            ffmpeg_path: ffmpeg_bin(),
            // 最後の -codec:a で上書きして Unknown encoder を誘発する
            ffmpeg_extra_args: vec!["-codec:a".to_string(), "nonexistent_codec".to_string()],
            lame_path: lame_bin(),
            gpu_offload: GpuOffloadMode::Off,
            temp_dir: temp_dir.clone(),
            bitrate_kbps: 48,
            output_sample_rate: 16_000,
            output_channels: 1,
            keep_audio: false,
        };

        let input_spec = AudioInputSpec {
            sample_rate: 48_000,
            channels: 1,
        };

        // 本番と同じ create_encoder 経路を使い、失敗時 cleanup wrapper も検証する。
        let mut encoder = create_encoder(&settings, input_spec)
            .expect("spawn ffmpeg. Ensure ffmpeg is in PATH or set GROQ_FFMPEG_PATH.");

        // 短い無音バッファを書き込む (1 チャンクで十分)
        let silent: Vec<i16> = vec![0; 48_000];
        // write_samples 自体は stdin write なので成功する可能性がある。
        // ffmpeg 側の失敗は finish() で検出される。
        let _ = encoder.write_samples(&silent);

        let result = encoder.finish();
        let err = result.expect_err("ffmpeg with nonexistent_codec must fail explicitly");
        let message = format!("{err:#}");
        // 暗黙 fallback していれば別 backend が成功して Ok を返すはず。
        // 失敗エラーには codec 名または ffmpeg のエラー文字列が含まれること。
        assert!(
            message.contains("nonexistent_codec") || message.contains("Unknown encoder"),
            "expected ffmpeg failure to mention the bad codec, got: {message}"
        );

        // keep_audio=false の失敗では部分出力も含めて残さない。
        let leftovers: Vec<_> = fs::read_dir(&temp_dir)
            .expect("read temp dir")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect();
        assert!(
            leftovers.is_empty(),
            "ffmpeg failure must remove partial output: {leftovers:?}"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
