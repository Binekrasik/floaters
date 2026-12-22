"""Command-line options every smoke test takes."""
import argparse
from pathlib import Path
import shutil
import tempfile

from . import REPOSITORY


def parser(description):
    """A parser with `--release` and `--artifacts`, for a script to add its own options to."""
    result = argparse.ArgumentParser(description=description)
    result.add_argument("--release", action="store_true", help="use target/release binaries")
    result.add_argument("--artifacts", type=Path,
                        help="fresh directory for logs and captures; keep it short, such as /tmp/smoke")
    return result


def require(parser, *tools):
    """Exits with a usage error unless every tool is installed."""
    for tool in tools:
        if not shutil.which(tool):
            parser.error(f"{tool} is required")


def binaries(args):
    """The directory of the binaries under test."""
    return REPOSITORY / "target" / ("release" if args.release else "debug")


def require_binaries(parser, args, *names):
    """Exits with a usage error unless every binary is built."""
    for name in names:
        if not (binaries(args) / name).exists():
            parser.error(f"missing {name}; build with cargo build --workspace --bins")


def artifacts(args, prefix):
    """The directory for this run's logs and captures, created when missing."""
    path = (args.artifacts or Path(tempfile.mkdtemp(prefix=prefix))).resolve()
    path.mkdir(parents=True, exist_ok=True)
    return path
