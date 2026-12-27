<div align="center">

<img src="icon.png" width="88" alt="BAREVoiceJP">

# BAREVoiceJP

**右 Alt を押して話すだけ。離した瞬間、思考がそのまま文字になる。**

Windows 10 / 11 (x64) 向け・完全ローカル音声入力

[![最新リリース](https://img.shields.io/github/v/release/benzo322/barevoicejp?color=4f46e5&label=release)](https://github.com/benzo322/barevoicejp/releases/latest)
[![ライセンス](https://img.shields.io/badge/license-MIT-059669)](LICENSE)
[![対応OS](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011%20(x64)-0078D4)](#動作環境)
[![ローカル完結](https://img.shields.io/badge/audio-local%20only%20%2F%20no%20cloud-0ea5e9)](#プライバシー)

[できること](#できること) · [使い方](#使い方) · [モデル](#モデル) · [インストール](#インストール) · [プライバシー](#プライバシー) · [開発](#開発)

<img src="docs/images/settings.png" width="760" alt="BAREVoiceJP の設定画面">

</div>

推論はすべて手元で完結する（sherpa-onnx / ONNX Runtime）。音声も認識結果も外部へ送らない。アカウント登録もクラウドも不要。

## なぜ作ったか

> AI と壁打ちするとき、キーボードで打つのが面倒になったのが始まりだった。
>
> 月額を取られるか、音声が勝手にクラウドへ飛ぶか、無料のローカルツールなら推論が重くて数秒待たされるか——数秒の沈黙で思考が途切れるのが、いちばん惜しかった。
>
> 相手は AI なので、手元で綺麗に清書する必要はない。必要なのは、頭の中のモヤモヤが**思考の速度のまま**文字になることだけ。だから「完全ローカル」と「離した瞬間に貼り付く」の 2 つを譲らなかった。

## できること

| | |
|---|---|
| **押して話すだけ**<br>`右 Alt` を押している間だけ録音。離すとその場で推論し、今のウィンドウへ `Ctrl+V` で貼り付ける。ホットキーは変更できる。 | **2 回押しで固定**<br>300ms 以内に 2 回押すと録音が固定され、手を離しても続く。止めるときは 1 回押す。 |
| **完全ローカル**<br>音声はメモリ上のバッファにしか置かず、ディスクへ書き出さない。アカウントもクラウドも不要。 | **5 種類のモデル**<br>日本語特化の高精度モデルから多言語対応まで。初回起動か設定画面から取得する。 |
| **ライブプレビュー**<br>話している間、画面下部の HUD に認識途中のテキストを逐次表示。確定前から自分の言葉が見える。 | **日本語向けの整形**<br>タグ除去、空白の正規化、辞書置換、英日境界のスペース補正。`words.txt` / `replacements.json` は保存すると次の発話から効く。 |
| **自動辞書**<br>貼り付け直後に書き直した誤変換を UI Automation で検知し、同じ修正を 2 回確認すると自動登録する。設定画面「辞書」で ON/OFF・閲覧・削除。 | **入力ゲインと自動カット**<br>レベルメーターを見ながら声量を調整。20% 未満の入力は語尾の 250ms ホールド付きで自動カット。 |
| **低遅延**<br>IME 参照の再利用、テキスト整形の最適化、無音トリミング、4 スレッド推論で、キーを離してから貼り付くまでの待ちを短縮。 | **常駐 UI**<br>タスクトレイ、グループ付きサイドバーの設定画面、録音レベルに反応するフローティングバー、通知音 4 テーマ。 |
| **実績カウンター**<br>累積文字数と貼り付け回数、推定のタイピング削減時間を表示。本文は保存しない。 | **セルフアップデート**<br>起動時に最新版を確認し、トレイの通知から設定画面を開いて更新できる。 |

## 仕組み

```mermaid
flowchart LR
    key["右 Alt 押下"] --> rec["マイク録音<br/>メモリ上のみ"]
    rec --> rel["離す"]
    rel --> prep["ハイパス・無音トリミング<br/>20% 未満は自動カット"]
    prep --> asr["ローカル推論<br/>sherpa-onnx / ONNX Runtime"]
    asr --> fmt["日本語整形<br/>辞書・英日スペース補正"]
    fmt --> paste["Ctrl+V で貼り付け"]
    rec -.->|"ライブプレビュー（任意）"| hud["画面下の HUD"]
    paste -.->|"書き直しを検知（任意）"| dict["自動辞書<br/>同じ修正を 2 回で学習"]
    dict -.-> fmt
```

音声も認識結果も PC の外へ出ない。外部通信はモデルのダウンロードと、GitHub Releases への更新確認だけ。

## 使い方

| 操作 | 動作 |
|---|---|
| `右 Alt` を押している間 | 録音。離すと推論して `Ctrl+V` で貼り付ける |
| `右 Alt` を 300ms 以内に 2 回押す | 録音を固定。止めるときは 1 回押す |
| 録音中に `Esc` | 録音を破棄して貼り付けない |
| トレイアイコンの右クリック | 「設定」または「終了」 |
| 設定画面の「入力」 | ホットキー、入力デバイス、入力ゲイン、ライブプレビューなど |

- **長い発話**: 最大 180 秒。15 秒を超える音声は無音位置で分割して認識するため、長文でも途中で切れない
- **ライブプレビュー**: 設定画面の「入力」で ON（または `--live-preview`）。対応モデルは SenseVoice / ReazonSpeech / Kanaria v1.0 で、画面下部のダークなカプセルに認識途中のテキストが最大 2 行で流れる。Parakeet JA と Haas-ja-v1.0 は推論が重いため対象外
- **誤操作ガード**: 200ms 未満の押下は捨てる。貼り付けは `Ctrl+V` 固定で、`--paste-modifier` に `ctrl` 以外を渡すと警告が出る
- **設定の保存**: 変更は即座に保存・反映される。詳細なキー一覧は [docs/configuration.md](docs/configuration.md)

## スクリーンショット

| モデル | 辞書（自動辞書） |
|---|---|
| <img src="docs/images/models.png" width="460" alt="モデル選択画面"> | <img src="docs/images/dictionary.png" width="460" alt="辞書と自動辞書の画面"> |
| **履歴と実績** | **オンボーディング** |
| <img src="docs/images/history.png" width="460" alt="履歴と実績の画面"> | <img src="docs/images/onboarding.png" width="460" alt="初回起動時のオンボーディング"> |

## モデル

| ID | 名前 | サイズ | 速度 | 精度 | 向いている用途 |
|---|---|---|---|---|---|
| `sensevoice` | SenseVoice | 約 155 MB | ★★★★★ | ★★★★☆ | 日英中韓広東語。既定・推奨。ライブプレビュー対応 |
| `reazonspeech` | ReazonSpeech | 約 680 MB | ★★★★☆ | ★★★★★ | 日本語特化。長い発話に強い。ライブプレビュー対応 |
| `haas-ja-v1.0` | Haas-ja-v1.0 | 約 480 MB | ★★★★☆ | ★★★★★ | 日本語特化。int8 量子化で省メモリ |
| `parakeet-ja` | Parakeet JA | 約 470 MB | ★★★☆☆ | ★★★★★ | NeMo Parakeet。日本語特化の高精度モデル。推論は重くライブプレビュー対象外 |
| `kanaria-v1.0` | Kanaria v1.0 | 約 290 MB | ★★★★☆ | ★★★★★ | 日本語特化。CPU で軽快に動く高精度モデル。ライブプレビュー対応 |

★5 つが最速・最高精度。本体はアプリに同梱せず、初回起動後に取得する。既定の配布元は sherpa-onnx の GitHub Releases（Haas-ja-v1.0 と Kanaria v1.0 は Hugging Face）。

- **迷ったら SenseVoice**（約 155 MB）。速くて多言語対応、既定モデル
- **日本語を重視**: ReazonSpeech（長文に強い）、Haas-ja-v1.0 / Kanaria v1.0（軽量・省メモリ）、Parakeet JA（最高精度・待ち時間は長め）
- **言語切り替え**: SenseVoice のみ対応（`ja` / `en` / `zh` / `ko` / `yue` / `auto`）。他のモデルは日本語専用
- Whisper 系（`whisper-base` / `whisper-small` / `whisper-turbo`）は 0.4.0 で廃止。既存の設定が Whisper を指している場合は、次回起動時に ReazonSpeech へ自動で切り替わる
- 自前のサーバーや共有フォルダから配りたい場合は [docs/self-hosted-models.md](docs/self-hosted-models.md) を参照

## インストール

[![Latest release](https://img.shields.io/github/v/release/benzo322/barevoicejp?color=4f46e5&label=download)](https://github.com/benzo322/barevoicejp/releases/latest) から `BAREVoiceJP-vX.Y.Z-win64.zip` を取得する。任意のフォルダへ展開し、`BAREVoiceJP.exe` を実行する。管理者権限は要らない。

| 手順 | やること | 補足 |
|---|---|---|
| 1 | ZIP を任意のフォルダへ展開 | ユーザーフォルダ配下を推奨（自動更新に書き込み権限が要る） |
| 2 | `BAREVoiceJP.exe` を起動し、オンボーディングでモデルを選んでダウンロード | 既定の SenseVoice で約 155 MB。進捗は設定画面に出る |
| 3 | `右 Alt` を押しながら話し、離す | 認識結果が今のウィンドウへ貼り付く |

> [!WARNING]
> 実行ファイルはコード署名されていないため、SmartScreen の警告が出ることがある。「詳細情報」→「実行」で起動できる。手順と SHA-256 の確認方法は ZIP 同梱の `README.txt` にある。警告を回避するために Defender 等を無効化しないこと。

### 動作環境

| 項目 | 要件 |
|---|---|
| OS | Windows 10 / 11 (x64) |
| ランタイム | WebView2 Runtime（Windows 11 は標準搭載、Windows 10 は Evergreen 版が必要） |
| ランタイム | Visual C++ 2015-2022 再頒布可能パッケージ (x64)。多くは導入済み |
| マイク | 入力デバイスが 1 つ以上 |
| ディスク | モデル用に 160 MB 〜 700 MB |

### アンインストール

1. 設定画面で自動起動をオフにする
2. トレイメニューからアプリを終了する
3. 配置したフォルダを削除する
4. 設定・履歴・モデルも消す場合は `%APPDATA%\BAREVoiceJP\` を削除する

## 辞書

| ファイル | 役割 | 反映 |
|---|---|---|
| `words.txt` | 単語辞書。1 行に 1 語。聞き取りの揺れを吸収して正式な表記へ置き換える | 保存すると次の発話から効く |
| `replacements.json` | ASR の戻り値を完全一致で置換する | 保存すると次の発話から効く |
| `auto_corrections.json` | 貼り付け直後の書き直しから学習する自動辞書（既定 ON） | 同じ修正を 2 回検知すると登録 |

`words.txt` — 読みは書かなくてよい。英語の読みは内蔵の読みと簡易変換、漢字は Windows IME（IFELanguage）から自動的に作る。読みを固定したい場合だけ `正式表記 : 読み` と書く。

```text
GitHub Actions
Docker
Figma
Notion
Copilot
```

読みを固定したい場合だけ:

```text
GitHub Actions : ギットハブアクションズ
```

`replacements.json`

```json
{
  "えーぴーあい": "API",
  "ぎっと": "git"
}
```

**自動辞書** — 貼り付け直後に自分で書き直した誤変換を学習する。設定画面の「辞書」→「自動辞書」で ON/OFF・登録エントリの確認・削除ができる。1 回だけ検知した学習待ちの項目も薄色で表示される。

- 同じ修正（誤変換 → 修正後）を 2 回検知すると自動登録され、次回以降の整形で置き換える
- 既存の IME 読み取得で前後の読みが一致する誤変換だけを拾い、単なる言い換えは学習しない
- 手動辞書（`words.txt` / `replacements.json`）と同じキーは学習せず、置換時も手動辞書を優先する
- 登録済みエントリを削除すると、そのペアは再学習しないようブロックリストへ入る
- パスワード欄は読まない。入力欄の本文は差分計算後に破棄し、保存するのは学習したペアだけ（ログにも本文を残さない）
- 貼り付け先が UI Automation 非対応のアプリでは静かに監視を諦める

その他の詳細（ファジー一致、保護リスト、設定画面での単語追加と読みの自動補完）は [docs/configuration.md](docs/configuration.md) を参照。`hotwords.txt` は受け付けるだけで、現行エンジンはホットワードを使わない。

## データの保存場所

すべて **`%APPDATA%\BAREVoiceJP\`**。exe を別のフォルダへ移したり、新しい ZIP を展開し直しても、このフォルダを消さない限りデータは残る。

```text
%APPDATA%\BAREVoiceJP\
  config.toml            # 設定 (UI が自動生成・保存)
  stats.json             # 累積実績 (文字数と回数だけ)
  history.json           # 認識履歴 (直近10件、本文を含む)
  words.txt              # 単語辞書
  replacements.json      # 完全一致置換
  auto_corrections.json  # 自動辞書 (誤変換ペア・保留・ブロック)
  hotwords.txt           # ホットワード (未対応)
  models\
  logs\
    app.log              # 5 MiB でローテーション、3世代保持
    update.log           # アップデートの適用結果
  updates\               # アップデートの一時ファイル
```

- exe と同じフォルダに空の `portable.txt` を置くと、ポータブルモードとして `%APPDATA%` を使わず exe の隣へ保存する
- 旧バージョン（0.2.0 以前）が exe の隣へ保存していたデータは、初回起動時に自動で `%APPDATA%\BAREVoiceJP\` へ引き継がれる（既存ファイルは上書きせず、`models\` は移動。移行後も旧ファイルは残る）
- 推論時間はログの `推論時間: <n> ms` に残る。音声と認識結果そのものはログに出さない（`--debug` でも出さない）

## プライバシー

| データ | 扱い |
|---|---|
| 音声 | メモリ上だけ。ディスクに書かない |
| 認識本文 | `history.json` の直近 10 件のみ。設定画面の「履歴」から全件クリアできる |
| 自動辞書 | 学習した誤変換ペアと回数のみ保存。パスワード欄は読まない |
| 実績 | `stats.json` は文字数と回数だけ。本文は入らない |
| 外部通信 | モデルのダウンロードと GitHub Releases への更新確認のみ。利用状況や識別子は送らない |
| 検証 | モデル取得後にサイズと SHA-256 を検証してから展開。更新 ZIP も SHA-256 を検証する |

- ライブプレビューの本文は、`--preview-log-text` を指定したときだけ `app.log` に残る（既定 OFF、動作確認用）
- リモートの配布元は HTTPS 必須。平文 HTTP はループバックだけ許可する
- アーカイブの受信・展開サイズに上限を設け、圧縮爆弾でディスクを埋められないようにしている
- 設定画面の WebView は埋め込みページ以外への遷移・新しい窓・権限要求を拒否する
- 推論中にフォーカスが別の窓へ移ったら貼り付けず、クリップボードに残す
- `model_base_url` に認証情報を書くと `config.toml` に平文で残る（ログと画面では伏せる）

## アップデート

設定画面の「一般」タブ、またはトレイの通知から最新版を確認・適用できる。起動から約 5 秒後にバックグラウンドでも確認する（オフライン時は何も表示しない）。

- 新バージョンを検知すると、トレイのバルーン通知と右クリックメニューの「アップデートあり (vX.Y.Z)」で知らせる
- 通知は同じバージョンにつきアプリ起動中 1 回だけ。通知やメニュー項目をクリックすると設定画面のアップデートカードが開く
- 設定画面を開いている間は「一般」に「更新」バッジを表示する
- 配布 ZIP の SHA-256 を検証してから、exe と同梱 DLL を差し替えて再起動する。失敗時は旧ファイルへ戻す
- Program Files など書き込み権限のない場所へ置いている場合は適用できない

## 既知の制限

- Windows x64 専用
- 貼り付けは `Ctrl+V` 固定
- モデル本体はリポジトリにも ZIP にも入っていない
- `--denoise` は受理するが効果はない（未実装）
- 自己アップデートは書き込み可能なフォルダに配置した場合のみ

## 開発

Rust（Win32 + WebView2）と、設定画面・オンボーディングの HTML/CSS/JS で構成する。ビルド、テスト、リリース手順は [docs/development.md](docs/development.md)、設定ファイルとコマンドライン引数は [docs/configuration.md](docs/configuration.md) を参照。

```text
src/       Rust (Win32 + WebView2)
src/web/   設定画面とオンボーディング
docs/      設定・開発・配布ドキュメント
tools/     スクリーンショット生成・アイコン生成・計測集計
```

- Rust 1.88 以降（edition 2024）、MSVC ツールチェーン、sherpa-onnx v1.13.8 Windows x64 SDK が必要
- `cargo test --locked` / `cargo clippy --all-targets --locked -- -D warnings` は CI（Windows）で実行される
- テキスト整形は音声なしで評価できる: `cargo run --release -- --eval tests/text_cases.json`

不具合報告・要望は [Issues](https://github.com/benzo322/barevoicejp/issues) へ。バージョン、Windows のバージョン、使用モデル、現象と再現手順、`logs\app.log` の関連部分を添えてほしい（本文は含まれない）。

## ライセンス

[MIT](LICENSE)。同梱・依存する外部コンポーネントには個別のライセンスが付く（配布 ZIP に [THIRD-PARTY-LICENSES.txt](docs/release/THIRD-PARTY-LICENSES.txt) を同梱）。sherpa-onnx (Apache-2.0)、ONNX Runtime (MIT)、WebView2 Runtime (Microsoft)、Rust クレート、各 ASR モデル。モデル本体は同梱していないので、再配布する場合は各モデルのライセンスを確認すること。
