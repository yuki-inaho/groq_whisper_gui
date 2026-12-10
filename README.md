# Groq Whisper GUI App

<p align="center">
  <img src="assets/groq-whisper-app-screenshot.png" alt="Groq Whisper App screenshot" width="480">
</p>

[Groq Whisper API](https://console.groq.com/docs/speech-to-text) を利用する Rust 製のGUI アプリです。アプリをフォーカスした状態でショートカットキーにより録音を開始・停止し、録音中に音声を逐次 MP3 エンコードし、停止後に文字起こし API を呼び出して結果をクリップボードへ反映します。

## 主な機能

| 機能 | 内容 | 補足 |
| --- | --- | --- |
| 録音開始 / 停止 | ショートカットキーで録音をトグルできます。 | 既定は `Space`。例えば`Ctrl+S` で開始、`Ctrl+E` で停止する等、分離運用もカスタマイズ可能です。 |
| 入力デバイス選択 | 使用するマイク入力デバイスを切り替えられます。 | PipeWire / PulseAudio / ALSA 環境を前提とします。 |
| 録音状態表示 | 録音中インジケータと簡易レベル表示を提供します。 | 状態確認をしながら録音できます。 |
| MP3 エンコード | 録音中の PCM を逐次 MP3 へ変換します。 | 既定は `lame`。`ffmpeg` も選択できますが、`libmp3lame` 対応ビルドが必要です。 |
| Groq Whisper 送信 | 録音停止後に Groq Whisper API へ音声を自動送信します。 | 手動アップロードなしで文字起こしまで進みます。 |
| クリップボード反映 | 転写結果を自動でクリップボードへ反映します。 | 他アプリへの貼り付けをすぐ行えます。 |
| クリップボードへ手動コピー | 「クリップボードへコピー」ボタンで直前の転写を任意のタイミングで再コピーできます。 | 自動反映を取りこぼした場合にも使えます。 |
| 転写中コピーの保留 | 『転写中のコピーは完了まで保留』トグル（既定 ON）が ON のとき、文字起こし中にコピーボタンを押しても前回の結果はコピーせず、完了後に新しい結果をコピーします。 | OFF にすると従来どおり直前の結果を即コピーします。設定は保存されず、起動時は常に ON です。転写に失敗した場合は予約を取り消します。 |
| 転写結果インジケータ | ステータス行の右端に、転写結果の番号 `#0`, `#1` と色丸を表示します。 | 初回結果の前は `#--`。結果ごとに色と番号が変わり、新しい転写が届いたことを識別できます。 |
| IME 非依存ショートカット (Linux) | IME が全角入力モードでもショートカットが動作します。 | `/dev/input` を読む evdev を利用。`input` グループ所属が必要です（後述）。 |
| キーボード接続の自動追従 (Linux) | キーボードの抜き差しや、input-remapper などによるデバイスの作り直しがあっても、約 1 秒以内に自動で監視をやり直します。 | アプリの再起動は不要です。監視状況はログと画面の「入力: …」表示で確認できます（後述）。 |
| Whisper モデル切替 | 使用する文字起こしモデルを切り替えられます。 | `whisper-large-v3-turbo` が既定、`whisper-large-v3` も選択できます。 |
| GPU オフロード設定 | GPU 利用モードを保持できます。 | `off / auto / cuda / qsv / amf / vaapi`。現状の音声専用 MP3 パイプラインでは主に拡張設定です。 |
| 実行結果の記録 | 最終転写時刻、文字数、clipboard 更新成否を保持します。 | 軽い動作確認やトラブルシュートに使えます。 |

## 前提条件

以下を事前に用意してください。

| 項目 | 必須度 | 用途 / 補足 |
| --- | --- | --- |
| Rust stable / `cargo` | 必須 | ビルドと実行に使用します。 |
| `lame` | 必須 | 既定の MP3 エンコーダーです。通常利用ではこれを使います。 |
| `ffmpeg` | 必須 | fixture のデコード、スモークテスト、`--mp3-encoder ffmpeg` 利用時に使用します。 |
| `ffprobe` | 必須 | 生成した音声の検証に使用します。通常は `ffmpeg` パッケージに含まれます。 |
| `curl`, `jq` | 必須 | API スモークテストや応答確認に使用します。 |
| `just` | 任意 | `justfile` のレシピを使う場合に導入します。 |
| `cargo-machete` | 任意 | `just machete` / `just quality` で未使用依存を確認する場合に導入します。 |
| テスト用音声 | 任意 | `just verify-local` のスモーク用です。未配置なら `scripts/create-fixture.sh` が決定的な短い音声を自動生成します。実 API の文字起こし確認には発話を含む音声を用意してください。 |
| Groq API キー | 必須 | 文字起こし API の呼び出しに必要です。 |
| マイク入力環境 | 必須 | PipeWire / PulseAudio / ALSA のいずれかを前提とします。 |
| X11 または Wayland セッション | 必須 | GUI 表示とクリップボード連携に必要です。 |
| `input` グループ所属 (Linux) | 任意 | IME 全角モードでもショートカットを効かせる evdev 入力に必要です。未所属でも半角入力時はショートカットが動作します。 |

- `--mp3-encoder ffmpeg` を使う場合は、`libmp3lame` 対応の `ffmpeg` ビルドが必要です。
- `ffmpeg` 側でエンコードに失敗しても、自動で `lame` へ切り替わることはありません。バックエンドは明示的に選択してください。

## インストール

### 1. Rust の導入

```bash
curl https://sh.rustup.rs -sSf | sh
source "$HOME/.cargo/env"
```

### 2. 依存パッケージの導入

Ubuntu 22.04 LTS / 24.04 LTS での利用を想定・動作確認しています。音声入力は PipeWire / PulseAudio / ALSA、クリップボード連携は X11 または Wayland を前提とします。

#### 2.1 必須パッケージ

```bash
sudo apt update
sudo apt install -y ffmpeg lame curl jq
```

`ffprobe` は通常 `ffmpeg` と一緒に導入されます。

#### 2.2 任意ツール

`justfile` を使う場合は、`just` を追加で導入してください。

```bash
cargo install just --locked
```

このリポジトリの `justfile` を使う場合は、導入後に `just build` や `just test` を実行できます。

`cargo-machete` は、未使用依存の確認を行う場合に追加で導入してください。

```bash
cargo install cargo-machete --locked
```

### 3. テスト用音声 fixture の準備

`just verify-local` のスモークテストは `data/test_rec.mp3` を使用します。リポジトリには音声ファイルを含めていないため、未配置の場合は次のコマンドで決定的な短い MP3 を生成できます。

```bash
just fixture
# または
bash scripts/create-fixture.sh
```

`just verify-local` と `scripts/smoke-encode.sh` は、既定の fixture が無い場合に自動生成します。生成音声はエンコード経路の確認用であり、実 API の文字起こし品質確認には発話を含む音声を指定してください。

### 4. API キーの設定

最低限、以下を設定してください。

```bash
export GROQ_API_KEY='gsk_xxx'
```

必要に応じて以下も利用できます。

```bash
export GROQ_BASE_URL='https://api.groq.com/openai/v1'
export GROQ_WHISPER_MODEL='whisper-large-v3-turbo'
export GROQ_WHISPER_LANGUAGE='ja'
export GROQ_MP3_ENCODER='lame'
export GROQ_LAME_PATH='/usr/bin/lame'
```

## ビルド

```bash
cargo build --release
# または
just build
# または
bash scripts/build.sh
```

`just build` と `bash scripts/build.sh` は、どちらも内部で `cargo build --release` を実行します。ビルド後の実行ファイルは `target/release/groq-whisper-app` に生成されます。

PATH の通った場所へ配置して使う場合は、たとえば以下のように配置できます。

```bash
install -Dm755 target/release/groq-whisper-app "$HOME/.local/bin/groq-whisper-app"
```

## 実行

以下の `groq-whisper-app` は、PATH の通った場所に配置済みのバイナリを前提としています。

### 既定起動

```bash
cargo run --release
# または
groq-whisper-app
```

### Debug UI で起動 (文字起こし内容がテキストボックスに表示されます)

```bash
just run-debug
# または
bash scripts/run-debug.sh
# または
groq-whisper-app --ui-mode debug
```

### 開始 / 停止ホットキーを分離して起動

```bash
cargo run --release -- --start-hotkey Ctrl+S --stop-hotkey Ctrl+E
# または
groq-whisper-app --start-hotkey Ctrl+S --stop-hotkey Ctrl+E
```

### MP3 バックエンドを明示して起動

```bash
# 既定の lame バックエンド
cargo run --release -- --mp3-encoder lame --lame-path /usr/bin/lame
# または
groq-whisper-app --mp3-encoder lame --lame-path /usr/bin/lame

# ffmpeg バックエンド（libmp3lame 必須）
cargo run --release -- --mp3-encoder ffmpeg
# または
groq-whisper-app --mp3-encoder ffmpeg
```

### ビットレート・出力設定を調整して起動

```bash
cargo run --release -- --bitrate-kbps 48 --output-sample-rate 16000 --output-channels 1
# または
groq-whisper-app --bitrate-kbps 48 --output-sample-rate 16000 --output-channels 1
```

### evdev を使わずに起動する (Linux)

ショートカットの不具合の切り分けや、evdev を使えない環境では、`/dev/input` を読まずにウィンドウのキー入力だけで動かせます。

```bash
cargo run --release -- --disable-evdev-hotkeys
# または
groq-whisper-app --disable-evdev-hotkeys
# または（環境変数）
GROQ_DISABLE_EVDEV_HOTKEYS=true groq-whisper-app
```

この場合、ショートカットはアプリのウィンドウにフォーカスがあり、IME が半角入力のときだけ効きます。設定は保存されないため、起動のたびに指定してください。

環境変数に指定できる値は `true` と `false` だけです（`1` や `yes` などはエラーになります）。

## 使い方

1. アプリを起動します。
2. 必要に応じて設定画面で入力デバイスを選択します。
3. アプリをフォーカスした状態で `Space` を押すと録音を開始します。
4. 発話します。
5. 再度 `Space` を押すと録音を停止します。
6. 録音停止後、Groq API へ自動送信されます。
7. 転写結果がクリップボードへ反映されます。
8. ステータス行右端の `#0`, `#1` と色丸は転写結果ごとに変わります。初回結果の前は `#--`。前回と色が変わったら、新しい転写結果が届いています。
9. Debug UI では転写結果とデバッグログを確認できます。
10. `q`キーあるいは `ESC`キーでアプリを終了できます。
11. 「クリップボードへコピー」ボタンで、直前の文字起こし結果を任意のタイミングでクリップボードへ再コピーできます。
12. 「転写中のコピーは完了まで保留」トグル（既定 ON）が ON のとき、文字起こし中に「クリップボードへコピー」を押しても前回の結果はコピーせず、完了後に新しい結果をコピーします（OFF にすると従来どおり即コピーします）。

## IME 全角入力モードでのショートカット (Linux)

Linux では IME (ibus / fcitx 等) が全角入力モード時にキー入力を横取りし、`Space` / `Esc` などのショートカットが効かないことがあります。本アプリは `/dev/input` をカーネル層で直接読む evdev により、IME の全角・半角に関わらずショートカットを動作させます（アプリにフォーカスがある時のみ反応します）。

この機能には `input` グループへの所属が必要です。

```bash
sudo usermod -aG input "$USER"
```

反映には再ログインが必要です。再ログインせずに試す場合は、`input` グループを付与して起動します。

```bash
newgrp input
# もしくは、その場限りで起動する場合（sg が ast-grep 等と衝突する環境では絶対パスを使用）:
/usr/bin/sg input -c 'groq-whisper-app'
```

`input` グループに所属していない場合でも、半角入力時は従来どおりショートカットが動作します。起動時のデバッグログ（`--ui-mode debug`）に evdev の有効・無効が出力されます。

### キーボードの再接続への追従

USB キーボードの抜き差しや、input-remapper のようにデバイスを作り直すツールの起動・停止があっても、アプリは `/dev/input` を約 1 秒ごとに確認し、キーボードが現れたら自動で監視を始め、消えたら監視を終えます。アプリの再起動は不要です。同じ名前で作り直されたデバイスも、新しいデバイスとして開き直します。

evdev を使うときも、ショートカットが実行されるのはアプリのウィンドウにフォーカスがあるときだけです。ほかのアプリで押したキーは実行されず、最小化中などに溜まった古いキー入力も実行せずに破棄します。

### ショートカットが効かないときの確認

まず、画面の「入力: …」表示を確認してください。

| 表示 | 意味 |
| --- | --- |
| `入力: evdev N 台` | N 台のキーボードを evdev で監視中です。IME が全角入力モードでもショートカットが効きます。 |
| `入力: ウィンドウ（evdev 0 台）` | 監視中のキーボードが 0 台のため、ウィンドウのキー入力を使っています。アプリにフォーカスがあり、IME が半角入力のときだけ効きます。キーボードを接続済みなのにこの表示が続く場合は、`input` グループへの所属を確認してください。キーボードが見つかれば、約 1 秒以内に自動で evdev へ切り替わります。 |
| `入力: ウィンドウ（--disable-evdev-hotkeys）` | フラグまたは環境変数 `GROQ_DISABLE_EVDEV_HOTKEYS` で evdev を無効にしています。 |
| `入力: ウィンドウ（evdev 利用不可）` | 起動時に evdev を開始できませんでした（例: `/dev/input` を読む権限がない）。理由は起動時のログに出ています。 |

次に、キーボードの監視状況をログで確認します。ログは標準エラー出力に `[groq-whisper-app] hotkey: …` の形で出力され、`--ui-mode debug` ではデバッグログ欄にも表示されます。

| ログ | 意味 |
| --- | --- |
| `キーボード監視開始: <名前> (<デバイスのパス>)` | キーボードの監視を始めました。起動時にすでに接続されているキーボードも同じ表示です。 |
| `キーボード監視終了: <名前> (<デバイスのパス>): <理由>` | そのキーボードの読み取りが終わりました。その後は 2 通りです。<br>・デバイスのノードが作り直された場合（抜き差し、input-remapper など）: 約 1 秒以内に、新しいノードに対する「監視開始」が続けて出ます。<br>・同じノードのまま読み取りだけが終わった場合（読み取りエラーなど）: 開いては即終了を繰り返さないよう、約 5 秒後に開き直し、成功すると「監視開始」が出ます。 |
| `ショートカット経路: evdev（監視 N 台）` / `ショートカット経路: ウィンドウのキー入力（…）` | 入力の経路を示します。起動時にも 1 回出ます（キーボードが見つかれば、最初の「監視開始」の直後に evdev、1 台も見つからなければウィンドウのキー入力）。その後は、監視中のキーボードが 0 台になる・0 台から戻るなどして経路が切り替わるたびに出ます。 |
| `最小化中などに溜まった古いキー入力 N 件を破棄しました。` | evdev 経由で届いたキーのうち、ウィンドウが更新されないまま 0.5 秒を超えて溜まっていたものを、実行せずに捨てた件数です（最小化していた間の打鍵が、復帰した瞬間にまとめて実行されるのを防ぎます）。ほかのアプリで押したキーは数えません。 |
| `入力デバイスの走査に失敗: <理由>` | `/dev/input` の一覧を取得できませんでした。同じ理由が続く間は 1 回しか出力せず、走査に成功すると次回から再び出力します。 |

`input` グループに所属しているかは、次のコマンドで確認できます。何も表示されない場合は、未所属か、所属させた後にまだ再ログインしていません。

```bash
id -nG | tr ' ' '\n' | grep -x input
```

## 開発者向け: キーボード接続検出の動作確認 (Linux)

実カーネルの uinput で仮想キーボード（名前は `groq-whisper-e2e-kbd`）を作って消し、アプリの監視処理が追従することを確認できます。

```bash
just e2e-hotplug       # 仮想キーボードの生成・破棄・再生成を検出できることを自動で確認
just e2e-uinput-cycle  # 仮想キーボードを 3 秒保持 → 消去 → 1 秒待機 → 再作成して 3 秒保持 → 消去（GUI の目視確認用）
```

- `/dev/uinput` に書き込める権限が必要です。開けない場合はテストが失敗します（skip しません）。
- 作成するのは、キーボードとして振る舞う仮想デバイスだけで、キー入力は一切送りません。ほかのアプリへ入力が届くことはありません。
- 実セッションの入力デバイスを増減させるため、`just verify-local` と `just test-ignored` には含まれません。
- `just e2e-uinput-cycle` はデバイスを作るだけです。アプリを `--ui-mode debug` で起動して、デバッグログに「キーボード監視開始」「キーボード監視終了」が出ることを確認してください。

## 主な CLI オプション

利用可能な CLI オプションは、実行時に `--help` または `-h` で確認してください。

```bash
cargo run --release -- --help
# または
groq-whisper-app --help
# または
groq-whisper-app -h
```
