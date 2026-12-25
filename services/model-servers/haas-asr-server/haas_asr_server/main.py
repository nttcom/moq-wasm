import argparse

from aiohttp import web

from haas_asr_server.model import HaasTranscriber
from haas_asr_server.server import DEFAULT_MAX_STREAMS, app


def main():
    parser = argparse.ArgumentParser(description="Serve Haas-ja over the OpenAI-compatible transcription API")
    parser.add_argument(
        "--model", default="third-intelligence/Haas-ja-v1.5", help="a Hugging Face model id or a .nemo file"
    )
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=8080)
    parser.add_argument(
        "--max-streams", type=int, default=DEFAULT_MAX_STREAMS, help="open /v1/stream sockets past which it answers 503"
    )
    args = parser.parse_args()
    # Loading before listening keeps /health failing, and Cloud Run's startup probe waiting, until the
    # model can answer.
    web.run_app(app(HaasTranscriber(args.model), args.max_streams), host=args.host, port=args.port)

