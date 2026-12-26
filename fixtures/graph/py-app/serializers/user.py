from models.user import User


class UserSerializer:
    fields = ["id", "name"]

    def dump(self, user: User) -> dict:
        return {field: getattr(user, field) for field in self.fields}
