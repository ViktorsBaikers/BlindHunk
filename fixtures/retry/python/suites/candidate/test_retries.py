from retries import retries


def test_none():
    assert retries(None) == 3


def test_zero():
    assert 0 <= retries(0) <= 5


def test_one():
    assert retries(1) == 1


def test_two():
    assert retries(2) == 2


def test_four():
    assert retries(4) == 4


def test_five():
    assert retries(5) == 5


def test_nine():
    assert retries(9) == 5
