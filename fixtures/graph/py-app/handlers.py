def handle_refund(order_id: int) -> str:
    return f"refund {order_id}"


def handle_cancel(order_id: int) -> str:
    return f"cancel {order_id}"
