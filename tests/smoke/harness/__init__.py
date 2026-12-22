"""What the smoke tests and benchmarks share: sessions, IPC, a private bus and argument handling.

Scripts run as `python3 -I tests/smoke/GROUP/NAME.py`, which leaves every directory of this
repository off the import path, so each one adds `tests/smoke` itself before importing `harness`.
"""
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parents[3]
