"""Runs one bot per HTTP request on Cloud Run.

`python -m moq_bot_job.serve <module>` listens on `0.0.0.0:$PORT` (default 8080). `POST /run`
starts `[sys.executable, "-m", <module>, *args]` with the request's environment and streams
`started`, a blank line every keep-alive interval, and `exited <returncode>` until the bot exits.
It writes `listening on port <n>` to stderr once bound, which names the port `PORT=0` got.
At startup it spawns one warm child that imports the module ahead of the request, so the import
runs while Cloud Run still allocates CPU. `GET /` answers 503 until that import finishes.
"""

import argparse
import json
import os
import signal
import subprocess
import sys
import threading
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

DEFAULT_PORT = 8080
DEFAULT_KEEPALIVE_SECONDS = 20.0
KEEPALIVE_SECONDS_ENV = "MOQ_BOT_JOB_KEEPALIVE_SECONDS"
TERM_WAIT_SECONDS = 10.0

OK = "ok\n"
STARTING = "starting\n"
BAD_REQUEST = "invalid body\n"
CONFLICT = "a bot is already running\n"
NOT_FOUND = "not found\n"
START_FAILED = "cannot start bot\n"


@dataclass
class _RunningBot:
    process: subprocess.Popen
    ready_fd: int | None = None
    exited: threading.Event = field(default_factory=threading.Event)
    returncode: int | None = None


class _BotServer(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, address: tuple[str, int], module: str, keepalive_seconds: float):
        self.module = module
        self.keepalive_seconds = keepalive_seconds
        self._lock = threading.Lock()
        self._start_lock = threading.Lock()
        self._active: _RunningBot | None = None
        self._warm: _RunningBot | None = None
        self._probe_ok = threading.Event()
        self._closing = False
        super().__init__(address, _Handler)
        self._spawn_warm()

    def is_ready(self) -> bool:
        return self._probe_ok.is_set()

    def begin_shutdown(self) -> None:
        with self._lock:
            self._closing = True

    def start_bot(self, args: list[str], env: dict[str, str]) -> _RunningBot | None:
        with self._start_lock:
            with self._lock:
                if self._active is not None:
                    return None
                warm = self._warm
                self._warm = None
                if warm is not None:
                    self._active = warm
            if warm is not None:
                try:
                    _send_warm_request(warm, args, env)
                    return warm
                except OSError:
                    with self._lock:
                        if self._active is warm:
                            self._active = None
            with self._lock:
                if self._active is not None:
                    return None
                process = subprocess.Popen(
                    [sys.executable, "-m", self.module, *args],
                    env={**os.environ, **env},
                    start_new_session=True,
                )
                bot = _RunningBot(process)
                self._active = bot
        threading.Thread(target=self._watch, args=(bot,), daemon=True).start()
        return bot

    def active_bot(self) -> _RunningBot | None:
        with self._lock:
            return self._active

    def _spawn_warm(self) -> None:
        with self._lock:
            if self._closing or self._warm is not None:
                return
            read_fd, write_fd = os.pipe()
            try:
                process = subprocess.Popen(
                    [sys.executable, "-m", "moq_bot_job.warm", self.module, str(write_fd)],
                    pass_fds=(write_fd,),
                    stdin=subprocess.PIPE,
                    start_new_session=True,
                )
            except OSError as error:
                os.close(read_fd)
                self._log(f"cannot start warm child for {self.module}: {error}\n")
                self._probe_ok.set()
                return
            finally:
                os.close(write_fd)
            bot = _RunningBot(process, ready_fd=read_fd)
            self._warm = bot
        threading.Thread(target=self._watch, args=(bot,), daemon=True).start()
        threading.Thread(target=self._watch_ready, args=(bot,), daemon=True).start()

    def _watch_ready(self, bot: _RunningBot) -> None:
        assert bot.ready_fd is not None
        try:
            ready = os.read(bot.ready_fd, 1)
        except OSError:
            ready = b""
        finally:
            os.close(bot.ready_fd)
        if not ready:
            with self._lock:
                closing = self._closing
            if not closing:
                self._log(f"warm child for {self.module} exited before it was ready\n")
        self._probe_ok.set()

    def _watch(self, bot: _RunningBot) -> None:
        bot.returncode = bot.process.wait()
        with self._lock:
            active = self._active is bot
            if self._warm is bot:
                self._warm = None
        if active:
            self._spawn_warm()
        with self._lock:
            if self._active is bot:
                self._active = None
        bot.exited.set()

    def _log(self, message: str) -> None:
        print(message, file=sys.stderr, flush=True)


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:
        pass

    @property
    def _bot_server(self) -> _BotServer:
        server = self.server
        assert isinstance(server, _BotServer)
        return server

    def do_GET(self) -> None:
        if self.path != "/":
            self._send_text(404, NOT_FOUND)
            return
        if not self._bot_server.is_ready():
            self._send_text(503, STARTING)
            return
        self._send_text(200, OK)

    def do_POST(self) -> None:
        if self.path != "/run":
            self._send_text(404, NOT_FOUND)
            return
        length = self._content_length()
        if length is None:
            self._send_text(400, BAD_REQUEST)
            return
        raw = self.rfile.read(length)
        try:
            body = json.loads(raw)
        except (UnicodeDecodeError, json.JSONDecodeError):
            self._send_text(400, BAD_REQUEST)
            return
        request = _parse_run_request(body)
        if request is None:
            self._send_text(400, BAD_REQUEST)
            return
        args, env = request
        try:
            bot = self._bot_server.start_bot(args, env)
        except OSError:
            self._send_text(500, START_FAILED)
            return
        if bot is None:
            self._send_text(409, CONFLICT)
            return
        self._stream_bot(bot)

    def _content_length(self) -> int | None:
        header = self.headers.get("Content-Length")
        if header is None:
            return 0
        try:
            length = int(header)
        except ValueError:
            return None
        return length if length >= 0 else None

    def _send_text(self, status: int, body: str) -> None:
        data = body.encode()
        try:
            self.send_response(status)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except OSError:
            pass

    def _stream_bot(self, bot: _RunningBot) -> None:
        self.close_connection = True
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/plain; charset=utf-8")
            self.send_header("Transfer-Encoding", "chunked")
            self.send_header("Connection", "close")
            self.end_headers()
        except OSError:
            pass
        self._write_chunk("started\n")
        while not bot.exited.wait(self._bot_server.keepalive_seconds):
            self._write_chunk("\n")
        self._write_chunk(f"exited {bot.returncode}\n")
        self._end_chunks()

    def _write_chunk(self, text: str) -> None:
        data = text.encode()
        try:
            self.wfile.write(f"{len(data):x}\r\n".encode() + data + b"\r\n")
            self.wfile.flush()
        except OSError:
            pass

    def _end_chunks(self) -> None:
        try:
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        except OSError:
            pass


def _parse_run_request(body: Any) -> tuple[list[str], dict[str, str]] | None:
    if not isinstance(body, dict):
        return None
    args = body.get("args")
    env = body.get("env")
    if not isinstance(args, list) or not all(isinstance(arg, str) for arg in args):
        return None
    if not isinstance(env, dict) or not all(isinstance(value, str) for value in env.values()):
        return None
    return args, env


def _send_warm_request(bot: _RunningBot, args: list[str], env: dict[str, str]) -> None:
    assert bot.process.stdin is not None
    data = json.dumps({"args": args, "env": env}).encode() + b"\n"
    try:
        bot.process.stdin.write(data)
        bot.process.stdin.flush()
    finally:
        bot.process.stdin.close()


def serve(module: str, port: int, keepalive_seconds: float) -> None:
    server = _BotServer(("0.0.0.0", port), module, keepalive_seconds)
    server._log(f"listening on port {server.server_port}")

    def handle_term(signum: int, frame: Any) -> None:
        server.begin_shutdown()
        bot = server.active_bot()
        if bot is not None:
            try:
                bot.process.terminate()
            except ProcessLookupError:
                pass
            if not bot.exited.wait(TERM_WAIT_SECONDS):
                try:
                    bot.process.kill()
                except ProcessLookupError:
                    pass
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, handle_term)
    try:
        server.serve_forever()
    finally:
        server.server_close()


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description="Run one bot per HTTP request")
    parser.add_argument("module", help="the bot module to run with python -m")
    args = parser.parse_args(argv)
    port = int(os.environ.get("PORT", str(DEFAULT_PORT)))
    keepalive_seconds = float(os.environ.get(KEEPALIVE_SECONDS_ENV, str(DEFAULT_KEEPALIVE_SECONDS)))
    serve(args.module, port, keepalive_seconds)


if __name__ == "__main__":
    main()
