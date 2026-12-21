import module_that_does_not_exist


def test_unreachable():
    assert module_that_does_not_exist
