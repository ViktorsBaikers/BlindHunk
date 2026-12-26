from celery import Celery

app = Celery("shop")


@app.task
def send_receipt(order_id: int) -> int:
    return order_id


def queue_receipt(order_id: int) -> None:
    send_receipt.delay(order_id)
