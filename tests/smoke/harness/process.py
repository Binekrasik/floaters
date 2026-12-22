"""Ending the process groups a test started."""
import os
import signal
import subprocess


def stop(processes, timeout=5):
    """Asks every group to exit, latest first, then kills the ones still running after `timeout`."""
    for process in reversed(processes):
        if process.poll() is None:
            signal_group(process, signal.SIGTERM)
    for process in processes:
        try:
            process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            signal_group(process, signal.SIGKILL)
            process.wait()


def signal_group(process, number):
    try:
        os.killpg(process.pid, number)
    except ProcessLookupError:
        pass
