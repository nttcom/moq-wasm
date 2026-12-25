# cohere-asr-server

`moq-meeting-transcriber` が `asr: cohere-transcribe-2` で呼び出す [Cohere Transcribe 2](https://huggingface.co/CohereLabs/cohere-transcribe-2.0) 用の vLLM イメージです（設計: [meeting-transcriber.md](../../../docs/architecture/ai-bots/meeting-transcriber.md)）。
モデルカードが指定する `vllm/vllm-openai:cohere-asr-v2` に、[vLLM 用の重み](https://huggingface.co/CohereLabs/cohere-transcribe-2.0-vllm)（約 4.3 GB）を同梱し、`/health` と `/v1/audio/transcriptions` を提供します。

- モデル名は `cohere-transcribe-2`（bot は `asr` の名前をモデル名として送る）。
- NVIDIA GPU（L4 で 1 基）が必須。

## ビルドとデプロイ

```shell
export PROJECT=your-project
export REGION=asia-southeast1
export IMAGE=${REGION}-docker.pkg.dev/${PROJECT}/cohere-asr/cohere-asr-server:<moq-wasm の revision>

# リポジトリルートで実行
gcloud artifacts repositories create cohere-asr --project=${PROJECT} --location=${REGION} --repository-format=docker
gcloud builds submit --project=${PROJECT} --region=${REGION} --tag=${IMAGE} \
  --machine-type=e2-highcpu-8 --disk-size=100 --timeout=3600s services/model-servers/cohere-asr-server
```

Cloud Run へのデプロイと IAM は [haas-asr-server](../haas-asr-server/README.md) と同じです（サービス名 `moqt-cohere-transcribe-2`、L4 1 基、IAM 認証必須）。
`BOT_DISPATCHER_TYPES` の `transcriber` に `--asr cohere-transcribe-2=<URL>` を追加します。

## ライセンス

`CohereLabs/cohere-transcribe-2.0-vllm` は Apache License 2.0 です（本リポジトリには含めずビルド時に取得）。
