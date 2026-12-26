import handlers


def dispatch(name: str, order_id: int) -> str:
    return getattr(handlers, name)(order_id)
