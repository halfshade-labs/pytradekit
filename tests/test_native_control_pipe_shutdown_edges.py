"""Check the limits of a close fence using a real process and standard I/O."""
import select
import subprocess
import sys
import threading

from .test_native_control_pipe_close import ObservedWriteLock, ObservedWriter
from .test_native_feed_views import view_client


def test_graceful_child_can_finish_when_writer_releases_during_close_grace():
    value = view_client()
    child = subprocess.Popen([sys.executable, "-I", "-c", "import sys; sys.stdin.buffer.read()"],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    value._child = child
    attempted = threading.Event()
    done = threading.Event()
    errors = []
    child.stdin = ObservedWriter(child.stdin, attempted)
    lock = value._write_lock
    value._write_lock = ObservedWriteLock(lock, attempted)

    def close():
        try:
            value.close()
        except BaseException as exc:
            errors.append(exc)
        finally:
            done.set()

    closer = threading.Thread(target=close, name="sdk-close-order")
    try:
        with lock:
            closer.start()
            assert attempted.wait(1)
            assert not done.wait(.35) and not child.stdin.closed
        assert done.wait(2) and not errors
        assert value._close_cleanup_complete and value._failure is None
        assert child.returncode == 0 and child.stdin.closed and child.stdout.closed
    finally:
        if child.poll() is None:
            child.kill()
        child.wait(timeout=2)
        closer.join(2)
        child.stdin.close()
        child.stdout.close()
        assert not closer.is_alive()


def test_fully_emitted_view_without_reply_still_latches_deadline_on_close():
    value = view_client()
    # The marker confirms receipt of a complete line. It is consumed by this
    # test and is deliberately never delivered to the SDK as a protocol reply.
    peer = ("import json,sys; print('ready',flush=True); line=sys.stdin.buffer.readline(); "
            "assert line.endswith(b'\\n') and json.loads(line)['type']=='feed_view'; "
            "print('received',flush=True); sys.stdin.buffer.read()")
    child = subprocess.Popen([sys.executable, "-I", "-c", peer], stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, bufsize=0)
    value._child = child
    result = []
    query = threading.Thread(target=lambda: result.append(value.feed_view()))
    try:
        assert select.select([child.stdout], [], [], 2)[0] and child.stdout.readline() == b"ready\n"
        query.start()
        assert select.select([child.stdout], [], [], 1)[0] and child.stdout.readline() == b"received\n"
        assert value._failure is None and query.is_alive()
        value.close()
        query.join(2)
        assert not query.is_alive() and result == [{}] and value._failure == "native feed view deadline"
        assert value._requests == value._request_metadata == {} and value._next == 1
        assert child.returncode == 0 and child.stdin.closed and child.stdout.closed
    finally:
        if child.poll() is None:
            child.kill()
        child.wait(timeout=2)
        if query.ident is not None:
            query.join(2)
        child.stdin.close()
        child.stdout.close()


def test_stdin_close_cancellation_after_write_lock_wait_preserves_remaining_grace():
    value = view_client()
    child = subprocess.Popen([sys.executable, "-I", "-c", "import sys; sys.stdin.buffer.read()"],
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
    value._child = child
    value._fail("first transport failure")
    waiting, done = threading.Event(), threading.Event()
    lock = value._write_lock
    cancellation = KeyboardInterrupt("cancelled after closing actual stdin")
    failures, waits = [], []
    real_wait = child.wait
    real_stdin = child.stdin

    class ObserveContendedAcquire(ObservedWriteLock):
        def acquire(self, *, timeout):
            if timeout > 0:
                waiting.set()
            return self.lock.acquire(timeout=timeout)

    def observe_wait(timeout):
        waits.append(timeout)
        return real_wait(timeout=timeout)

    class CancelAfterPhysicalClose(ObservedWriter):
        def close(self):
            was_open = not self.stream.closed
            super().close()
            if was_open:
                raise cancellation

    def close():
        try:
            value.close()
        except BaseException as exc:
            failures.append(exc)
        finally:
            done.set()

    child.wait = observe_wait
    child.stdin = CancelAfterPhysicalClose(real_stdin, waiting)
    value._write_lock = ObserveContendedAcquire(lock, waiting)
    closer = threading.Thread(target=close, name="sdk-close-order")
    try:
        with lock:
            closer.start()
            assert waiting.wait(2)
            assert not done.wait(.35) and not child.stdin.closed
        assert done.wait(2) and failures == [cancellation]
        assert failures[0] is cancellation and value._failure == "first transport failure"
        assert child.returncode == 0 and child.stdin.closed and child.stdout.closed
        assert len(waits) == 1 and 0 < waits[0] < 6.75
        assert not value._close_cleanup_complete
        value.close()
        assert value._close_cleanup_complete and waits[1:] == [7]
    finally:
        if child.poll() is None:
            child.kill()
        real_wait(timeout=2)
        closer.join(2)
        real_stdin.close()
        child.stdout.close()
