def retries(value):
    count = value or 3
    return min(count, 5)
