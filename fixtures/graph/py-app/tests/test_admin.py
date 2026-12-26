from models.user import Admin, User


def test_admin_inherits():
    assert issubclass(Admin, User)
