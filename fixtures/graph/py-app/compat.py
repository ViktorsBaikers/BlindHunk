try:
    from .speedups import dumps
except ImportError:
    from .slow import dumps

__all__ = ["dumps"]
