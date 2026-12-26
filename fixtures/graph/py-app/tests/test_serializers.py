from models.user import User
from serializers.user import UserSerializer


def test_user_fields():
    user = User(id=1, name="a")
    assert UserSerializer().dump(user) == {"id": 1, "name": "a"}
