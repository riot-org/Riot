"""report 模块。"""

VERSION = "1.4.2"


def render(rows):
    return "\n".join(map(str, rows))
