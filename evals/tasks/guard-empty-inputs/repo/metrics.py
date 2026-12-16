"""一组简单的统计函数。"""


def mean(values):
    return sum(values) / len(values)


def median(values):
    s = sorted(values)
    mid = len(s) // 2
    if len(s) % 2:
        return s[mid]
    return (s[mid - 1] + s[mid]) / 2


def spread(values):
    return max(values) - min(values)


def variance(values):
    m = sum(values) / len(values)
    return sum((v - m) ** 2 for v in values) / len(values)


def first_last(values):
    return values[0], values[-1]


def top(values, n=3):
    return sorted(values, reverse=True)[:n]
