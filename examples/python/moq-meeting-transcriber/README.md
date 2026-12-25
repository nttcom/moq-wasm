# moq-meeting-transcriber

Meeting（`examples/browser/examples/meeting`）の全参加者の音声を書き起こし、MSF event timeline で配信する Pipecat bot です（設計: [meeting-transcriber.md](../../../docs/architecture/ai-bots/meeting-transcriber.md)）。

起動オプション `asr` で音声認識バックエンドを選択します:

| `asr` | モデル | 実行先 |
| --- | --- | --- |
| `whisper`（既定） | faster-whisper `small`（`--model` で変更） | bot 内 CPU |
| `granite-speech-5-470m` | Granite Speech 5.0 470m | bot 内 CPU |
| `cohere-transcribe-2.0-nano` | [Cohere Transcribe 2.0 Nano](https://huggingface.co/CohereLabs/cohere-transcribe-2.0-nano) | bot 内 CPU |
| `kanaria-v1.0` | [Kanaria v1.0](https://huggingface.co/Parakeet-Inc/kanaria) | bot 内 CPU |
| `haas-ja-ternary` | [Haas-ja v1.5 Ternary](https://huggingface.co/StudioYebisu-ship-it/Haas-ja-v1.5-Ternary-4bit) | bot 内 CPU |
| `qwen3-asr` | Qwen3-ASR-1.7B | GPU Cloud Run（[asr-on-cloud-run.md](../../../services/model-servers/asr-on-cloud-run.md)） |
| `granite-speech-5-2b` | Granite Speech 5.0 2b | GPU Cloud Run（同上） |
| `haas-ja` | Haas-ja-v1.5 | GPU Cloud Run（[haas-asr-server](../../../services/model-servers/haas-asr-server/README.md)） |
| `cohere-transcribe-2` | Cohere Transcribe 2 | GPU Cloud Run（[cohere-asr-server](../../../services/model-servers/cohere-asr-server/README.md)） |

`haas-ja` では起動オプション `style` で出力スタイルを選べます。`verbatim`（既定、フィラーや言い直しも書く）か `intended`（話者が言おうとした文）で、ほかの `asr` に `style` を付けると起動に失敗します。

Meeting の選択肢は `transcriber` bot type の `choices` で設定します（例: `haas-ja` の `verbatim` と `intended`、`cohere-transcribe-2`、`cohere-transcribe-2.0-nano`、`kanaria-v1.0`、`haas-ja-ternary`）。ページは `GET /bot-types/transcriber` で受け取った一覧を表示し、選んだ `options` をそのまま `POST /bots/transcriber` に送ります。ほかの認識器を使う場合も、bot に設定した `asr` を `choices` に追加します。

```mermaid
sequenceDiagram
    participant P as Page
    participant T as temporary-apps
    participant S as bot-dispatcher
    participant B as bot
    participant R as Relay
    P->>T: POST /bots/transcriber {namespace_prefix, options: {asr, style?}}
    T->>S: POST /bots/transcriber (launch token)
    S->>B: 起動 (bot id)
    B->>S: POST /bots/transcriber/{id}/token
    B->>R: SUBSCRIBE_NAMESPACE {app}/{room}
    R->>B: PUBLISH_NAMESPACE {app}/{room}/alice
    B->>R: catalog (joining FETCH) + audio
    Note over B: Silero VAD + ASR（参加者ごと）
    B->>R: transcript ({app}/{room}/bots/transcriber)
    loop 5 秒ごと
        B->>S: POST /bots/transcriber/{id}/heartbeat
    end
```

## 起動

`uv sync --all-packages`（Rust ツールチェーン必須、初回はモデル取得）のうえ、[`bot-dispatcher`](../../../services/bot-dispatcher/README.md) の `BOT_DISPATCHER_TYPES` に追加します:

```json
{
  "transcriber": {
    "launcher": { "kind": "local", "program": "<リポジトリ>/examples/python/.venv/bin/python" },
    "args": [
      "-m", "moq_meeting_transcriber.bot", "--relay-url", "https://127.0.0.1:4433", "--insecure",
      "--asr", "haas-ja=<haas-asr-server の URL>"
    ],
    "grace_seconds": 30,
    "max_seconds": 3600,
    "max_running": 2,
    "choices": [
      { "id": "haas-ja", "label": "Haas-ja (GPU)", "options": { "asr": "haas-ja" } },
      { "id": "haas-ja-intended", "label": "Haas-ja intended (GPU)",
        "options": { "asr": "haas-ja", "style": "intended" } },
      { "id": "haas-ja-ternary", "label": "Haas-ja v1.5 Ternary (CPU)",
        "options": { "asr": "haas-ja-ternary" } }
    ]
  }
}
```

- Meeting からは一時アプリ経由（`TEMPORARY_APPS_BOT_TYPES` に `transcriber` を含める）で起動・停止します。
- 参加者がおらず書き起こしも完了した状態が `grace_seconds`（30 秒）続くと終了します。

## オプション

共通オプションは [moq-bot-job](../moq-bot-job/README.md) を参照してください。

| オプション | 既定値 | 内容 |
| --- | --- | --- |
| `--model` | `small` | `whisper` 用 faster-whisper モデル |
| `--asr NAME=URL` | なし | OpenAI 互換 ASR エンドポイント（複数可、`asr: NAME` で選択） |
| `--gcloud-auth` / `--metadata-auth` | なし | `--asr` 呼び出しに ID トークンを付与（ローカル: `gcloud` / Cloud Run: メタデータサーバ） |

## トラック

`{app}` は一時アプリの appId（`temp-…`）。

| namespace | track | 内容 |
| --- | --- | --- |
| `{app}/{room}/{user}` | `catalog`, 音声トラック（Meeting では `camera_audio`） | 参加者音声（Opus LOC の最低ビットレートを購読） |
| `{app}/{room}/bots/transcriber` | `transcript` | `draft-ietf-moq-msf-02` §8 の event timeline。`{"T": 発話開始 ms, "data": {"speaker", "text"}}` |
| `{app}/{room}/bots/transcriber` | `status` | `{"asr": 名前, "state": "starting"\|"ready"}` |
| `{app}/{room}/bots/transcriber` | `captions` | 話している途中の文字（`haas-ja` のみ）。1 group 1 object で `{"T": 発話開始 ms, "speaker", "text": これまでの全文}`。確定した文字は `transcript` に入る |

## テスト

```shell
uv run pytest
```
