"""Comparing captures."""
from PIL import ImageChops


def differs(a, b, tolerance=1):
    """Whether two captures differ by more than `tolerance`, which composition's dithering may add."""
    return a.size != b.size or any(high > tolerance for _, high in ImageChops.difference(a, b).getextrema())
