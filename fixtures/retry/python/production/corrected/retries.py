def retries(value):
    count = 3 if value is None else value
    return min(count, 5)
