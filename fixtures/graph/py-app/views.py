from .helpers import *
from .models import User as U


def profile_url(user_id: int, name: str) -> str:
    user = U(id=user_id, name=name)
    return f"/users/{user.id}/{slugify(user.name)}"
