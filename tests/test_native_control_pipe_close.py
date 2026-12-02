"""Real pipe shutdown ordering. The peer counts bytes and never accepts an owner."""
import errno
import os
import select
import subprocess
import sys
import threading

import pytest

from .test_native_feed_views import view_client
from .test_native_public_market_receipts import owner


class ObservedWriter:
    def __init__(self, stream, progress):
        self.stream = stream
        self.progress = progress

    def close(self):
        self.stream.close()
        self.progress.set()

    def __getattr__(self, name):
        return getattr(self.stream, name)


class ObservedWriteLock:
    def __init__(self, lock, progress):
        self.lock = lock
        self.progress = progress

    def acquire(self, *args, **kwargs):
        if threading.current_thread().name == "sdk-close-order":
            self.progress.set()
        return self.lock.acquire(*args, **kwargs)

    def release(self):
        self.lock.release()


@pytest.mark.parametrize("route,prefix,prior,expected_failure", [
    ("view", 0, None, None),
    ("owner", 0, None, "native child unavailable"),
    ("view", 1, None, "native child unavailable"),
    ("view", 0, "first transport fault", "first transport fault"),
])
def test_close_during_writable_control_preserves_fd_and_first_failure(
        monkeypatch, route, prefix, prior, expected_failure):
    value = view_client()
    # A separate process confirms the exact bytes consumed up to genuine stdin EOF.
    # The partial case deliberately sends one real byte before the close barrier.
    child = subprocess.Popen(
        [sys.executable, "-I", "-c",
         "import sys; sys.exit(0 if len(sys.stdin.buffer.read()) == int(sys.argv[1]) else 25)",
         str(prefix)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    value._child = child
    os.set_blocking(child.stdin.fileno(), False)
    selected = threading.Event()
    progress = threading.Event()
    child.stdin = ObservedWriter(child.stdin, progress)
    value._write_lock = ObservedWriteLock(value._write_lock, progress)
    child_fd = child.stdin.fileno()
    real_select, real_write = select.select, os.write
    written, fd_closed_on_resume = [], []

    def write(fd, data):
        if fd == child_fd:
            sent = real_write(fd, data[:1] if prefix and not written else data)
            written.append(sent)
            return sent
        return real_write(fd, data)

    def observe_writable(readers, writers, errors, timeout):
        result = real_select(readers, writers, errors, timeout)
        if child.stdin in result[1] and sum(written) == prefix:
            selected.set()
            # The frozen implementation closes the FD here; a coordinated close
            # reaches the same barrier when it tries to acquire the writer's lock.
            if not progress.wait(2):
                raise AssertionError("close never reached the actual transport")
            fd_closed_on_resume.append(child.stdin.closed)
        return result

    monkeypatch.setattr(os, "write", write)
    monkeypatch.setattr(select, "select", observe_writable)
    results, errors = [], []

    def invoke():
        try:
            results.append(value.feed_view() if route == "view" else value.validate_owner(owner(), "admission"))
        except BaseException as exc:
            errors.append(exc)

    def close():
        try:
            value.close()
        except BaseException as exc:
            errors.append(exc)

    query = threading.Thread(target=invoke, name="sdk-read-order")
    closer = threading.Thread(target=close, name="sdk-close-order")
    try:
        query.start()
        assert selected.wait(2), "RPC did not reach the real writable pipe"
        if prior:
            value._fail(prior)
        closer.start()
        query.join(2)
        closer.join(2)
        assert not query.is_alive() and not closer.is_alive() and not errors
        assert results == [{}] and value._failure == expected_failure
        assert fd_closed_on_resume == [False] and sum(written) == prefix
        assert child.returncode == 0 and child.stdin.closed and child.stdout.closed
        assert value.feed_view() == {} and value._next == 1
        value.close()
        assert value._close_cleanup_complete and value._requests == value._request_metadata == {}
        assert value._failure == expected_failure
    finally:
        progress.set()
        if query.ident is not None:
            query.join(2)
        if child.poll() is None:
            child.kill()
        child.wait(timeout=2)
        if closer.ident is not None:
            closer.join(2)
        child.stdin.close()
        child.stdout.close()


def test_active_feed_view_broken_pipe_still_fences_and_retains_first_failure():
    value = view_client()
    read_fd, write_fd = os.pipe()
    os.close(read_fd)
    with os.fdopen(write_fd, "wb", buffering=0) as writer:
        value._child.stdin = writer
        assert value.feed_view() == {}
        first = value._failure
        assert first and os.strerror(errno.EPIPE) in first
        assert not value._closed and value._next == 1
        assert value.feed_view() == {} and value._next == 1 and value._failure == first
        assert value._requests == value._request_metadata == {}
