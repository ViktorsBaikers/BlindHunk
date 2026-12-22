import urllib.request

urllib.request.urlopen("https://pypi.org/simple/", timeout=10)


def test_fetch():
    assert True
