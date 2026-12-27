# 設定ファイルとコマンドライン

## `config.toml`

`%APPDATA%\BAREVoiceJP\config.toml` に置く。設定画面での変更は即座に保存・反映される。CLI 引数は `config.toml` の値をさらに上書きする（保存はしない）。

| キー | 既定値 | 内容 |
|---|---|---|
| `first_run` | `true` | オンボーディングを表示するか |
| `model` | `sensevoice` | 使用モデル ID |
| `model_base_url` | `""` | モデル配布元。空なら公式（sherpa-onnx GitHub / Hugging Face）。`https://...` / UNC / 絶対パスで任意の配布元。平文 HTTP はループバックのみ |
| `hotkey` | `alt_r` | 押している間だけ録音するキー |
| `autostart` | `false` | Windows ログオン時に自動起動 |
| `device` | （なし） | 入力デバイスの番号、または名前の一部 |
| `language` | `ja` | SenseVoice の認識言語（`ja` / `en` / `zh` / `ko` / `yue`） |
| `num_threads` | `4` | CPU 推論スレッド数（1〜4）。既存の `config.toml` に値が保存済みならそちらが優先される（旧既定 `2` の設定は自動移行されない） |
| `sound_start` / `sound_finish` | `true` | 録音開始・終了の通知音 |
| `sound_volume` | `0.55` | 通知音の音量（0.0〜1.0） |
| `sound_theme` | `soft` | `soft` / `pop` / `chime` / `subtle` |
| `floating_bar` | `true` | フローティングバーを表示 |
| `live_preview` | `false` | 発話中に VAD + 逐次再推論で仮テキストを更新（SenseVoice / ReazonSpeech / Kanaria v1.0 のみ） |
| `auto_dictionary` | `true` | 貼り付け直後の書き直しから誤変換を学習して自動辞書へ登録する |
| `preview_log_text` | `false` | ライブプレビューの認識本文をデバッグログへ出す |
| `input_gain` | `1.0` | ソフト側の入力ゲイン（0.2〜3.0）。サンプルへ掛けてから ±1.0 にクランプする |

`model_base_url` と `preview_log_text` は設定画面に項目がなく、`config.toml` を直接編集する（変更後は再起動）。

Whisper 系（`whisper-base` / `whisper-small` / `whisper-turbo`）は廃止した。既存の `config.toml` に残っていてもエラーにはせず、`reazonspeech` へ自動で切り替える。

## コマンドライン

```
BAREVoiceJP [オプション]
```

| オプション | 既定値 | 内容 |
|---|---|---|
| `--model NAME` | `sensevoice` | `sensevoice` / `reazonspeech` / `haas-ja-v1.0` / `parakeet-ja` / `kanaria-v1.0` |
| `--model-dir DIR` | `%APPDATA%\BAREVoiceJP\models/<name>` | モデルのディレクトリ |
| `--hotkey KEY` | `alt_r` | 録音キー |
| `--device SPEC` | 既定デバイス | 入力デバイス番号、または名前の一部 |
| `--language LANG` | `ja` | SenseVoice の言語（`auto` も可） |
| `--num-threads N` | `4` | CPU スレッド数（1〜4） |
| `--provider NAME` | `cpu` | ONNX Runtime execution provider |
| `--hotwords-score F` | `2.0` | ホットワードスコア（現行エンジンは未対応） |
| `--highpass` / `--no-highpass` | ON | 80 Hz ハイパスフィルタ（ゲート・推論の前段） |
| `--denoise` / `--no-denoise` | OFF | RNNoise ノイズリダクション（未実装・指定しても無効） |
| `--pre-roll-ms MS` | `200` | 押下直前の音声を含める長さ |
| `--min-duration-ms MS` | `200` | これ未満の押下は破棄 |
| `--paste-delay-ms MS` | `50` | クリップボード設定から貼り付けまでの待機 |
| `--paste-modifier MOD` | `ctrl` | 貼り付けの修飾キー。`ctrl` 以外は警告が出て無視される |
| `--restore-clipboard` / `--no-restore-clipboard` | OFF | 貼り付け後に元のクリップボードを復元 |
| `--itn` / `--no-itn` | ON | SenseVoice の逆テキスト正規化 |
| `--live-preview` / `--no-live-preview` | OFF | 発話中の逐次プレビュー（SenseVoice / ReazonSpeech / Kanaria v1.0 のみ） |
| `--preview-log-text` | OFF | プレビューの認識本文をデバッグログへ出す。`--debug` と併用。有効にすると本文がログに残る |
| `--fuzzy` | ON | 辞書のあいまい一致を有効化 |
| `--no-fuzzy` | — | あいまい一致を無効化（完全一致のみ） |
| `--list-devices` | — | 入力デバイス一覧を表示して終了 |
| `--eval FILE` | — | テキスト整形の評価ケースを実行して終了 |
| `--sweep` | — | `--eval` 時にファジーしきい値 70/75/80/85 を比較 |
| `--debug` | — | デバッグログを出す（`%APPDATA%\BAREVoiceJP\logs\app.log` にも記録） |
| `--console` | — | デバッグビルドでコンソールを残す（リリースは常に非表示） |
| `--help` | — | ヘルプを表示して終了 |

## 開発用の計測環境変数

設定画面・`config.toml` には追加しない開発・実テスト用のオプトイン。詳細と集計方法は `docs/development.md` を参照。

| 環境変数 | 内容 |
|---|---|
| `BAREVOICEJP_METRICS_LOG` | 1 発話ごとの JSONL 計測ログ出力先。未設定なら無効 |
| `BAREVOICEJP_METRICS_TEXT` | `1` で認識テキスト本文も JSONL に含める（既定: 保存しない） |
| `BAREVOICEJP_METRICS_WAV_DIR` | 前処理前後の WAV を保存するディレクトリ（既定: 保存しない） |

## `stats.json`

設定画面のステータスカードに出す累積実績。`%APPDATA%\BAREVoiceJP\stats.json` に、数値だけを保存する。

| キー | 内容 |
|---|---|
| `total_chars` | 導入からの総入力文字数（Unicode スカラー値単位） |
| `total_sessions` | 貼り付けに成功した発話の総回数 |
| `today_chars` | 当日の入力文字数。ローカル日付が変わると 0 に戻る |
| `today_date` | `today_chars` が属するローカル日付（`YYYY-MM-DD`） |

- 本文も音声も保存しない（本文は `history.json` 側）
- 加算は `Ctrl+V` の送信まで成功した時点。貼り付け先が変わって送らなかった場合は数えない
- 書き込みは `stats.json.tmp` へ書き切って `sync_all` してから置き換える。途中でクラッシュしても既存ファイルは壊れない
- 推定削減時間は 200 文字/分で換算する（`total_chars / 200` 分）。60 分以上は「約 X.X 時間」で出す
- 消せば 0 から再集計。壊れた JSON は警告をログに出して 0 から始める

## `auto_corrections.json`

設定画面「辞書」の「自動辞書」で学習した置換ペアを保存する。`replacements.json` とは別ファイルで、手動辞書より低優先。

```json
{
  "entries": [
    { "from": "構成", "to": "校正" }
  ],
  "pending": [
    { "from": "雨", "to": "飴", "count": 1 }
  ],
  "blocked": [
    { "from": "今日", "to": "本日" }
  ]
}
```

- `entries` は 2 回検知して自動登録されたペア。整形時に手動辞書（`words.txt` / `replacements.json`）と衝突するキーは使わない
- `pending` は 1 回だけ検知した保留ペアと回数。設定画面では薄色で表示され、同じペアをもう 1 回検知すると `entries` へ昇格する
- `blocked` は設定画面から削除したペア。以降の監視で同じペアを無視する
- 誤変換かどうかは既存の IME 読み取得（かなは正規化）で前後の読みが一致するかで判定し、言い換えは登録しない
- パスワード欄は読まず、入力欄の本文は差分計算後に破棄する。保存するのは変更範囲のペアと回数だけ
- 書き込みは一時ファイル経由の原子的保存。壊れていたら警告をログに出して空として扱う

## `history.json`

確定した認識テキストを、ローカル日時とモデル名つきで直近10件だけ `%APPDATA%\BAREVoiceJP\history.json` に保存する。

- 設定画面の「履歴」タブに新しい順で並ぶ
- 各行のコピーボタンでクリップボードへ送れる
- 「全件クリア」で `history.json` ごと空にする
- 書き込みは `history.json.tmp` へ書いて `sync_all` してから置き換える
- 壊れていたら警告をログに出し、空の履歴で起動する
