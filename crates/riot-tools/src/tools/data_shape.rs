//! 大块数据的"形状"：存成文件之后，告诉模型它长什么样。
//!
//! 很多数据处理只需要知道结构 —— 有哪些字段、数组多长、每项是什么格式 ——
//! 剩下的交给脚本去算。把几万字的原文塞进上下文既贵，又挤掉真正要想的东西。
//! 所以抓到的大响应体写进文件（见 browser.rs 的 `save`），回给模型的只有
//! 路径、大小和这里算出来的摘要。
//!
//! 认得三种：
//! - **JSON**：逐层列字段和类型；数组给长度、看第一项的结构，标量数组给
//!   前几个样本。
//! - **JSONP**（`cb({...})`，国内行情接口常见）：剥掉回调名再按 JSON 看，
//!   并说明外面包了一层 —— 脚本读文件时要先剥。
//! - 其余：行数 + 开头几行原文（CSV、HTML、纯文本都靠这个认出来）。

use serde_json::Value;

/// 摘要最多多少行。再多就不是"形状"了。
const MAX_LINES: usize = 60;
/// 一个对象最多列多少个键。
const MAX_KEYS: usize = 30;
/// 最多往下看几层。
const MAX_DEPTH: usize = 6;
/// 字符串样本最多多少字。
const SAMPLE_CHARS: usize = 60;
/// 非 JSON 时给开头几行。
const HEAD_LINES: usize = 15;
/// 非 JSON 时每行最多多少字。
const HEAD_LINE_CHARS: usize = 200;

/// 数据的种类，决定存文件时的扩展名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Json,
    /// `cb({...})` 包着的 JSON。
    Jsonp,
    Text,
}

impl Kind {
    pub fn extension(self) -> &'static str {
        match self {
            Kind::Json => "json",
            // 不是合法 JSON，别叫 .json —— 脚本 json.load 会当场报错。
            Kind::Jsonp => "js",
            Kind::Text => "txt",
        }
    }
}

/// 看一眼数据：种类 + 给模型的形状摘要。
pub fn describe(text: &str) -> (Kind, String) {
    let trimmed = text.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return (Kind::Json, json_shape(&v));
    }
    if let Some((callback, inner)) = unwrap_jsonp(trimmed)
        && let Ok(v) = serde_json::from_str::<Value>(inner)
    {
        let mut out = format!(
            "JSONP：外面包了一层 `{callback}(...)`，读文件时先去掉这层再按 JSON 解析。\n"
        );
        out.push_str(&json_shape(&v));
        return (Kind::Jsonp, out);
    }
    (Kind::Text, text_head(text))
}

/// `cb(...)` / `cb(...);` → (回调名, 括号里的内容)。回调名只认标识符和点。
fn unwrap_jsonp(s: &str) -> Option<(&str, &str)> {
    let open = s.find('(')?;
    let name = s[..open].trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '.')
    {
        return None;
    }
    let body = s.trim_end().trim_end_matches(';').trim_end();
    let inner = body.strip_suffix(')')?;
    Some((name, &inner[open + 1..]))
}

fn json_shape(v: &Value) -> String {
    let mut lines = Vec::new();
    walk(v, "", 0, &mut lines);
    if lines.len() > MAX_LINES {
        let more = lines.len() - MAX_LINES;
        lines.truncate(MAX_LINES);
        lines.push(format!("…（结构还有 {more} 行没列出）"));
    }
    lines.join("\n")
}

/// 一行一个字段：`<缩进>名字: 类型（样本）`。对象和数组展开到下一层。
fn walk(v: &Value, label: &str, depth: usize, out: &mut Vec<String>) {
    let pad = "  ".repeat(depth);
    let head = if label.is_empty() {
        pad.clone()
    } else {
        format!("{pad}{label}: ")
    };
    match v {
        Value::Object(map) => {
            out.push(format!("{head}object（{} 个键）", map.len()));
            if depth >= MAX_DEPTH {
                return;
            }
            for (k, child) in map.iter().take(MAX_KEYS) {
                walk(child, k, depth + 1, out);
            }
            if map.len() > MAX_KEYS {
                out.push(format!("{pad}  …另有 {} 个键", map.len() - MAX_KEYS));
            }
        }
        Value::Array(items) => {
            let Some(first) = items.first() else {
                out.push(format!("{head}array（空）"));
                return;
            };
            if is_scalar(first) {
                let samples: Vec<String> = items.iter().take(3).map(scalar_sample).collect();
                out.push(format!(
                    "{head}array（{} 项）of {}，例：{}",
                    items.len(),
                    type_name(first),
                    samples.join(" | ")
                ));
            } else {
                out.push(format!("{head}array（{} 项），第一项：", items.len()));
                if depth < MAX_DEPTH {
                    walk(first, "", depth + 1, out);
                }
            }
        }
        _ => out.push(format!("{head}{}，例：{}", type_name(v), scalar_sample(v))),
    }
}

fn is_scalar(v: &Value) -> bool {
    !matches!(v, Value::Object(_) | Value::Array(_))
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn scalar_sample(v: &Value) -> String {
    match v {
        Value::String(s) => format!("\"{}\"", clip(s, SAMPLE_CHARS)),
        other => other.to_string(),
    }
}

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        format!("{}…", s.chars().take(max).collect::<String>())
    }
}

fn text_head(text: &str) -> String {
    let total = text.lines().count();
    let mut out = format!("文本，共 {total} 行。开头：\n");
    for line in text.lines().take(HEAD_LINES) {
        out.push_str(&clip(line, HEAD_LINE_CHARS));
        out.push('\n');
    }
    if total > HEAD_LINES {
        out.push_str(&format!("…（还有 {} 行）", total - HEAD_LINES));
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_逐层列字段_数组看第一项() {
        let s = r#"{"rc":0,"data":{"code":"600519","klines":["2024-01-02,1700.0,1710.5","2024-01-03,1711.0,1690.2"],"list":[{"t":1,"v":2.5}]}}"#;
        let (kind, shape) = describe(s);
        assert_eq!(kind, Kind::Json);
        assert!(shape.contains("rc: number，例：0"), "{shape}");
        assert!(shape.contains("code: string，例：\"600519\""), "{shape}");
        assert!(shape.contains("klines: array（2 项）of string，例：\"2024-01-02,1700.0,1710.5\""), "{shape}");
        assert!(shape.contains("list: array（1 项），第一项："), "{shape}");
        assert!(shape.contains("v: number，例：2.5"), "{shape}");
    }

    #[test]
    fn jsonp_剥掉回调再看() {
        let (kind, shape) = describe("jQuery1123_456({\"data\":{\"n\":3}});");
        assert_eq!(kind, Kind::Jsonp);
        assert_eq!(kind.extension(), "js");
        assert!(shape.starts_with("JSONP：外面包了一层 `jQuery1123_456(...)`"), "{shape}");
        assert!(shape.contains("n: number，例：3"), "{shape}");
    }

    #[test]
    fn 不是_json_给开头几行() {
        let csv = (0..40).map(|i| format!("2024-01-{i:02},1,2,3")).collect::<Vec<_>>().join("\n");
        let (kind, shape) = describe(&csv);
        assert_eq!(kind, Kind::Text);
        assert!(shape.starts_with("文本，共 40 行。开头：\n2024-01-00,1,2,3"), "{shape}");
        assert!(shape.ends_with("…（还有 25 行）"), "{shape}");
        // 括号不配对、前缀不是标识符的不当 JSONP。
        assert_eq!(describe("<html>(x)</html>").0, Kind::Text);
    }

    #[test]
    fn 很大的结构有上限() {
        let mut obj = serde_json::Map::new();
        for i in 0..100 {
            obj.insert(format!("k{i:03}"), Value::from(i));
        }
        let (_, shape) = describe(&Value::Object(obj).to_string());
        assert!(shape.contains("object（100 个键）"));
        assert!(shape.contains("…另有 70 个键"), "{shape}");
        assert!(shape.lines().count() <= MAX_LINES + 1);
    }

    #[test]
    fn 空数组和长字符串() {
        let long = "x".repeat(500);
        let (_, shape) = describe(&format!("{{\"a\":[],\"s\":\"{long}\"}}"));
        assert!(shape.contains("a: array（空）"));
        assert!(shape.contains(&format!("\"{}…\"", "x".repeat(SAMPLE_CHARS))));
    }
}
