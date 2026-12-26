from models.order import Order


class OrderSerializer:
    fields = ["id", "total"]

    def dump(self, order: Order) -> dict:
        return {field: getattr(order, field) for field in self.fields}
