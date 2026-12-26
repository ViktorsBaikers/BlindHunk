from dataclasses import dataclass


@dataclass
class User:
    """A person with an account."""

    id: int
    name: str


class Admin(User):
    """A user who may administer."""
