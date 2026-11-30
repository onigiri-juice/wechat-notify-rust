//! `zvariant::Value` 的小工具：宽松地取出字符串 / 布尔 / 整数 / 字符串数组。
//!
//! D-Bus 服务返回的 variant 具体类型常因实现而异（例如 `GetSystemInfo` 用
//! `b` 表示勿扰、用 `s` 表示时段），这里统一做宽松转换。

use zbus::zvariant::Value;

pub fn as_string(v: &Value<'_>) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.to_string()),
        Value::ObjectPath(p) => Some(p.to_string()),
        Value::Signature(s) => Some(s.to_string()),
        Value::Value(inner) => as_string(inner),
        _ => None,
    }
}

pub fn as_string_list(v: &Value<'_>) -> Vec<String> {
    match v {
        Value::Array(a) => a.iter().filter_map(as_string).collect(),
        Value::Value(inner) => as_string_list(inner),
        _ => Vec::new(),
    }
}

pub fn as_bool(v: &Value<'_>) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        // 个别实现会返回 0/1
        Value::U32(n) => Some(*n != 0),
        Value::I32(n) => Some(*n != 0),
        Value::Value(inner) => as_bool(inner),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_and_list() {
        let v = Value::from("hello");
        assert_eq!(as_string(&v).as_deref(), Some("hello"));
        let v = Value::from(vec!["a".to_string(), "b".to_string()]);
        assert_eq!(as_string_list(&v), vec!["a", "b"]);
    }

    #[test]
    fn bool_values() {
        assert_eq!(as_bool(&Value::from(true)), Some(true));
        assert_eq!(as_bool(&Value::from(0u32)), Some(false));
    }

    #[test]
    fn unwraps_variant() {
        let inner = Value::from("x");
        let v = Value::Value(Box::new(inner));
        assert_eq!(as_string(&v).as_deref(), Some("x"));
    }
}
