"""io_utils 模块。"""

VERSION = "1.4.2"


def read(path):
    with open(path) as f:
        return f.read()
