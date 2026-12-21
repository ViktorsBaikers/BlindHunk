def retries(value):
    count = min(value or 3, 5)
    return count
