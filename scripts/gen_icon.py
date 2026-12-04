#!/usr/bin/env python3
"""占位图标生成器已停用。正式图标的母版是 assets/riot-logo.svg。

改图标改那份 SVG，然后分两步重新导出：

1. SVG → 1024 的 PNG（两处是同一张图）：
     uv run --with resvg-py python -c "import resvg_py, pathlib; \
p = bytes(resvg_py.svg_to_bytes(svg_path='assets/riot-logo.svg', width=1024, height=1024)); \
[pathlib.Path(f).write_bytes(p) for f in ('assets/riot-logo.png', 'src/assets/riot-icon.png')]"

2. PNG → src-tauri/icons/ 下的各尺寸：
     pnpm tauri icon src/assets/riot-icon.png
"""

import sys

if __name__ == "__main__":
    sys.exit(
        "正式图标的母版是 assets/riot-logo.svg，不要再跑这个脚本。"
        "重新导出的两步命令见本文件开头的说明。"
    )
