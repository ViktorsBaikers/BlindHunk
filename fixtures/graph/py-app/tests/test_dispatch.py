from dispatch import dispatch


def test_dispatch_refund():
    assert dispatch("handle_refund", 7) == "refund 7"
