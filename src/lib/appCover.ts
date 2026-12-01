/**
 * 用户选的封面图 → 要交给宿主的 data: 网址。
 *
 * 封面只在卡片和详情页头部当缩略图用，而用户随手选的多半是一张几兆的截图
 * 或照片 —— 它要进应用包、随应用分享，所以先在这里缩到够用的大小。小图、
 * 本来就合适的图原样用（GIF 的动画、PNG 的透明都留着）。
 */

import { t } from "../i18n";

/** 长边最多多少像素。详情页头部 216px 宽，三倍屏也用不到这么多。 */
const MAX_SIDE = 1280;
/** 不超过这么大、尺寸也合适的图原样用。 */
const KEEP_BYTES = 1024 * 1024;
/** 宿主认的格式（按文件头认，见 apps.rs 的 image_ext）。 */
const ACCEPTED = /^image\/(png|jpeg|webp|gif)$/;

/** 文件选择框的 accept。 */
export const COVER_ACCEPT = "image/png,image/jpeg,image/webp,image/gif";

function load(url: string): Promise<HTMLImageElement> {
  return new Promise((resolve, reject) => {
    const img = new Image();
    img.onload = () => resolve(img);
    img.onerror = () => reject(new Error(t("host.apps.coverBad")));
    img.src = url;
  });
}

function read(file: Blob): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(String(r.result));
    r.onerror = () => reject(new Error(t("host.apps.coverBad")));
    r.readAsDataURL(file);
  });
}

export async function coverDataUrl(file: File): Promise<string> {
  const url = URL.createObjectURL(file);
  try {
    const img = await load(url);
    const scale = Math.min(1, MAX_SIDE / Math.max(img.naturalWidth, img.naturalHeight, 1));
    if (scale === 1 && file.size <= KEEP_BYTES && ACCEPTED.test(file.type)) return await read(file);
    const canvas = document.createElement("canvas");
    canvas.width = Math.max(1, Math.round(img.naturalWidth * scale));
    canvas.height = Math.max(1, Math.round(img.naturalHeight * scale));
    const ctx = canvas.getContext("2d");
    if (!ctx) throw new Error(t("host.apps.coverBad"));
    ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
    // 可能带透明的格式先试 PNG；缩完还是大（多半是照片）就转 JPEG。
    if (file.type !== "image/jpeg") {
      const png = canvas.toDataURL("image/png");
      if (png.length <= (KEEP_BYTES * 4) / 3) return png;
    }
    // JPEG 没有透明：在图的下面垫一层白，不然透明处是黑的。
    ctx.globalCompositeOperation = "destination-over";
    ctx.fillStyle = "#ffffff";
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    return canvas.toDataURL("image/jpeg", 0.86);
  } finally {
    URL.revokeObjectURL(url);
  }
}
