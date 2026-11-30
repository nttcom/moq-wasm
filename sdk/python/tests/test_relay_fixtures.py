import subprocess
import sys

import pytest

from tests.conftest import Relay, running


def test_a_shared_relay_that_exited_fails_its_next_test_at_once():
    # Arrange: a relay process another process killed
    process = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    process.kill()
    process.wait()
    relay = Relay("moqt://127.0.0.1:1", 1, process)

    # Act / Assert
    with pytest.raises(pytest.fail.Exception, match="exited with code -9"):
        running(relay)
