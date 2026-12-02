import logging
from collections.abc import Iterator
from contextlib import contextmanager


class FailingHandler(logging.Handler):
    def emit(self, record: logging.LogRecord) -> None:
        raise RuntimeError("handler failed")


@contextmanager
def failing_handler(logger_name: str) -> Iterator[None]:
    failing_logger = logging.getLogger(logger_name)
    failing = FailingHandler()
    failing_logger.addHandler(failing)
    failing_logger.propagate = False
    try:
        yield
    finally:
        failing_logger.removeHandler(failing)
        failing_logger.propagate = True
