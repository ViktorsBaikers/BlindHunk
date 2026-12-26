from billing.age import is_adult
from identity.age import can_register


def test_age_boundary():
    assert is_adult(18)
    assert can_register(18)
