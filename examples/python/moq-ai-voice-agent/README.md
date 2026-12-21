# moq-ai-voice-agent

`examples/browser/examples/moq-ai-voice-agent` と音声会話する Pipecat bot です。STT・LLM・TTS に Gemini を使い、音声は [`MoqWasmTransport`](https://nttcom.github.io/moq-wasm/docs/python/moq_wasm/pipecat.html#MoqWasmTransport) で送受信します。

```mermaid
flowchart LR
    P[Page] -->|マイク| I[transport.input]
    I --> F[先頭参加者の音声のみ]
    F --> S[GeminiSTTService]
    S --> U[Silero VAD]
    U --> L[GoogleLLMService]
    L --> T[GeminiTTSService]
    T --> O[transport.output]
    O -->|声| P
    U -.->|発話| X[transcript track]
    O -.->|再生開始文| X
    X -.-> P
```

| 役割 | 既定のモデル | 選択肢 |
| --- | --- | --- |
| 音声認識 | `gemini-transcribe-live-1` | `gemini-transcribe-live-1`, `chirp_3` |
| 応答 | `gemini-4-hydrogen` | `gemini-4-hydrogen`, `gemini-3.8-flash`, `gemini-3.1-pro-preview` |
| 音声合成 | `gemini-3.8-flash-lite-tts`（声: `Kore`） | `gemini-3.8-flash-lite-tts`, `gemini-3.8-flash-tts`, `chirp3-hd` |

- Gemini API（`GOOGLE_API_KEY`）または Vertex AI（`--vertex-project` + ADC）を使用します（Vertex AI 時は STT/TTS のクライアントを差し替えます）。
- `chirp_3` は pipecat の `GoogleSTTService`（Cloud Speech-to-Text v2、`us`）、`chirp3-hd` は `GoogleTTSService`（Cloud Text-to-Speech の Chirp 3 HD 音声）を使います。どちらも Google Cloud の ADC で認証します。
- 話者分離のため最も早く入室した 1 人の音声のみ処理し、退出時に次の参加者へ切り替えます。最初の入室時には bot から挨拶します。

## 起動

一時アプリで Join 後「bot を参加させる」を押すと、[`bot-dispatcher`](../../../services/bot-dispatcher/README.md) が `voice-agent` として起動します（Public モード不可。参加者がいない状態が 30 秒続くか、最大 1 時間で終了）。

ローカルでは [Google AI Studio](https://aistudio.google.com/apikey) で Gemini API キーを取得し、`uv sync --all-packages`（Rust ツールチェーン必須）のうえ `GOOGLE_API_KEY=<key>` 付きで `bot-dispatcher` を起動して `BOT_DISPATCHER_TYPES` に追加します:

```json
{
  "voice-agent": {
    "launcher": { "kind": "local", "program": "<リポジトリ>/examples/python/.venv/bin/python" },
    "args": ["-m", "moq_ai_voice_agent.bot", "--relay-url", "https://127.0.0.1:4433", "--insecure"],
    "grace_seconds": 30,
    "max_seconds": 3600,
    "max_running": 4
  }
}
```

Vertex AI を使う場合は `GOOGLE_API_KEY` の代わりに `args` へ `--vertex-project <プロジェクト ID>` を足します（ローカルは `gcloud auth application-default login`）。

## オプション

共通オプションは [moq-bot-job](../moq-bot-job/README.md) を参照してください。ページが選んだ値は bot-dispatcher から `--options <JSON>` で届きます。キーはすべて省略可能で、省略時は既定値（従来の動作）です。未知のキーや値は bot が参加前にエラーで終了します。

| キー | 既定値 | 内容 |
| --- | --- | --- |
| `stt` | `gemini-transcribe-live-1` | 音声認識モデル。`gemini-transcribe-live-1`（Gemini Live）または `chirp_3`（Cloud Speech-to-Text v2、`us`） |
| `llm` | `gemini-4-hydrogen` | 応答モデル。`gemini-4-hydrogen`、`gemini-3.8-flash`、`gemini-3.1-pro-preview` |
| `tts` | `gemini-3.8-flash-lite-tts` | 音声合成モデル。`gemini-3.8-flash-lite-tts`、`gemini-3.8-flash-tts`、`chirp3-hd`（Chirp 3 HD、声は `Kore`） |
| `situation` | `assistant` | bot の役割。`assistant`、`english-teacher`、`mental-health`、`online-friend`、`moq-wasm-support`、`clinic-reception` |
| `language` | `ja` | 言語。`ja` または `en`。システムプロンプト、STT・TTS の言語、固定の挨拶に使う（`english-teacher` は学習者が英語を話すため、STT・TTS・挨拶は常に `en`） |

- システムプロンプトと挨拶は bot 側のレジストリにあり、`--options` からプロンプト本文は渡せません。
- `chirp_3` と `chirp3-hd` は Google Cloud の ADC で認証するため、`--vertex-project` と同じ認証情報が必要です。
- その他のオプション: `--vertex-project`（指定プロジェクトの Vertex AI を使用。未指定時は `GOOGLE_API_KEY`）

## トラック

`{app}` は一時アプリの appId（`temp-…`）。

| namespace | track | 内容 |
| --- | --- | --- |
| `{app}/moq-ai-voice-agent/{room}/{user}` | `catalog`, `mic_audio` | ページのマイク音声 |
| `{app}/moq-ai-voice-agent/{room}/bots/voice-agent` | `catalog`, `audio` | bot の音声 |
| `{app}/moq-ai-voice-agent/{room}/bots/voice-agent` | `transcript` | `draft-ietf-moq-msf-02` §8 の event timeline。`{"T": ms, "data": {"role": "user"\|"assistant", "text", "turn", "interim"?}}`。返答は文の再生ごとに累積全文を同一 `turn`（最初のレコードの ms）で送信。ユーザー発話は認識途中の断片を同一 `turn`（最初の断片の ms）と `interim: true` で累積表示し、確定時に同じ `turn` の final レコード（`interim` なし）で置き換える。断片を送った後に確定テキストなしで終わった発話は、同じ `turn` の空 `text` の final レコードで取り消す |

## テスト

```shell
uv run pytest
```
