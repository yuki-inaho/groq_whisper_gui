#!/bin/sh
# encoder の単体テスト用に、ffmpeg / lame の代わりに起動される偽ツール。
#
# - 最後の引数を出力パスとみなす (ffmpeg は `-y <out>`、lame は `- <out>` で終わる)。
# - 受け取った引数を 1 行 1 引数で `<out>.args` に記録する (引数列の特性化テスト用)。
# - stdin を EOF まで読み捨てた後、`<out>.mode` の内容 (無ければ ok) に応じて終了する。
#     ok                  : `<out>` に 10 バイトを書いて成功する
#     unknown_libmp3lame  : ffmpeg の libmp3lame 非対応時と同じ stderr を出して失敗する
#     fail                : 汎用の stderr を出して失敗する
#
# テスト実行中にこのファイルへ書き込まないこと (書き込み中の fd を子プロセスが継承すると
# 実行時に ETXTBSY になりうるため、リポジトリにコミットした実行可能ファイルとして使う)。

for out; do :; done

printf '%s\n' "$@" > "$out.args"
cat > /dev/null

mode=ok
if [ -f "$out.mode" ]; then
  mode=$(cat "$out.mode")
fi

case "$mode" in
  ok)
    printf 'fake-audio' > "$out"
    ;;
  unknown_libmp3lame)
    echo "Unknown encoder 'libmp3lame'" >&2
    exit 1
    ;;
  fail)
    echo "fake tool failure" >&2
    exit 1
    ;;
  *)
    echo "unknown fake tool mode: $mode" >&2
    exit 2
    ;;
esac
