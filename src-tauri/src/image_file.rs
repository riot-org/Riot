//! 界面附图：读用户选中的图片文件，转成 base64 交给前端。
//!
//! 只有界面用（附件按钮、拖进来的文件），所以放在宿主。读出来的内容随
//! `turn.submit` 发给内核，字段名和内核的 `ImageInput` 一致。

/// 读回来的一张图。字段名和内核的 `ImageInput` 对齐 —— 前端读完直接原样发回来。
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageOutput {
    pub media_type: String,
    pub data: String,
    /// 文件名。界面上给附件条做标签用。
    pub name: String,
}

/// 磁盘上的图片文件读进来的上限（原始字节）。
///
/// base64 之后会涨三分之一，所以这个数要比单图上限小一截。
const MAX_IMAGE_FILE: u64 = 3_500_000;

/// 读一个图片文件。
///
/// `[约束]` 类型按**扩展名**判断，而且只认这几种。不认的一律拒绝 ——
/// 把一个 PDF 当 image/png 发出去，服务方要么 400、要么解出一张坏图，
/// 而报错完全不会指向"类型判错了"。
pub async fn read_image(path: &str) -> Result<ImageOutput, String> {
    let p = std::path::Path::new(path);
    let ext = p
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let media_type = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        other => {
            return Err(format!(
                "unsupported image type .{other}; only png / jpg / gif / webp can be attached as images"
            ));
        }
    };

    // 豁免理由：这是宿主层，读的是用户亲手选的那个文件，注入 FileSystem
    // 抽象在这里没有意义（见 clippy.toml 的说明）。
    #[allow(clippy::disallowed_methods)]
    let meta = tokio::fs::metadata(p)
        .await
        .map_err(|e| format!("cannot read {path}: {e}"))?;
    if meta.len() > MAX_IMAGE_FILE {
        return Err(format!(
            "image is {} MB, over the {} MB limit; crop or shrink it first",
            meta.len() / 1_000_000,
            MAX_IMAGE_FILE / 1_000_000,
        ));
    }

    #[allow(clippy::disallowed_methods)]
    let bytes = tokio::fs::read(p)
        .await
        .map_err(|e| format!("cannot read {path}: {e}"))?;

    use base64::Engine as _;
    Ok(ImageOutput {
        media_type: media_type.to_owned(),
        data: base64::engine::general_purpose::STANDARD.encode(&bytes),
        name: p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只认几种图片扩展名。
    ///
    /// `[约束]` 把 PDF 当 image/png 发出去，服务方要么 400、要么解出一张
    /// 坏图，而报错完全不指向"类型判错了"。
    #[tokio::test]
    async fn 不认识的扩展名直接拒() {
        let e = read_image("/tmp/whatever.pdf").await.expect_err("该拒");
        assert!(e.contains("png"), "报错要说清能附什么：{e}");
        // 文件压根不存在也是这个结论 —— 扩展名先判，省一次磁盘访问。
        assert!(!e.contains("读不到"), "不该先去读盘：{e}");
    }
}
