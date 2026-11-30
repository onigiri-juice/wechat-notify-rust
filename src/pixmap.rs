//! SNI `IconPixmap`（`a(iiay)`）解析与帧分类。
//!
//! 与 Python 版 `sni.classify_pixmap` 一致：
//! - 取面积最大的一张 pixmap；
//! - 像素为 ARGB32 网络字节序（每像素 A R G B）；
//! - Alpha > 32 计为不透明，占比低于阈值判为「熄灭帧」；
//! - 转成 RGBA 供通知 `image-data` 与 GTK 横幅使用；
//! - 帧签名 = md5(原始字节) 前 12 位。

use md5::{Digest, Md5};
use zbus::zvariant::Value;

/// 一次 `IconPixmap` 的分类结果。
#[derive(Debug, Clone)]
pub struct Frame {
    pub sig: String,
    pub blank: bool,
    pub w: i32,
    pub h: i32,
    /// RGBA 字节序，可直接用于 image-data / GdkPixbuf
    pub rgba: Vec<u8>,
    /// 不透明像素占比（调试 / 测试用）
    #[allow(dead_code)]
    pub opaque_ratio: f64,
}

impl Frame {
    pub fn is_usable(&self) -> bool {
        self.w > 0 && self.h > 0 && self.rgba.len() >= (self.w as usize * self.h as usize * 4)
    }
}

/// 解析并分类 `a(iiay)`；无有效像素时返回 None。
pub fn classify(pixmaps: &[(i32, i32, Vec<u8>)], blank_ratio: f64) -> Option<Frame> {
    let (w, h, raw) = pixmaps
        .iter()
        .filter(|(w, h, data)| *w > 0 && *h > 0 && data.len() >= (*w as usize) * (*h as usize) * 4)
        .max_by_key(|(w, h, _)| (*w as i64) * (*h as i64))?;

    let (w, h) = (*w, *h);
    let n = (w as usize) * (h as usize);

    // 不透明像素统计 + ARGB -> RGBA
    let mut opaque = 0usize;
    let mut rgba = vec![0u8; n * 4];
    for i in 0..n {
        let s = i * 4;
        let a = raw[s];
        if a > 32 {
            opaque += 1;
        }
        rgba[s] = raw[s + 1];
        rgba[s + 1] = raw[s + 2];
        rgba[s + 2] = raw[s + 3];
        rgba[s + 3] = a;
    }
    let ratio = opaque as f64 / n as f64;
    let sig = signature(raw);

    Some(Frame {
        sig,
        blank: ratio < blank_ratio,
        w,
        h,
        rgba,
        opaque_ratio: ratio,
    })
}

/// 从 zbus 的 `v`（内含 `a(iiay)`）解析。
pub fn classify_value(value: &Value<'_>, blank_ratio: f64) -> Option<Frame> {
    classify(&extract(value)?, blank_ratio)
}

fn extract(value: &Value<'_>) -> Option<Vec<(i32, i32, Vec<u8>)>> {
    let arr = match value {
        Value::Array(a) => a,
        // 兼容 Get 返回的 variant 包装
        Value::Value(inner) => return extract(inner),
        _ => return None,
    };

    let mut out = Vec::new();
    for item in arr.iter() {
        let Value::Structure(st) = item else {
            continue;
        };
        let fields = st.fields();
        if fields.len() < 3 {
            continue;
        }
        let (Some(w), Some(h), Some(data)) =
            (as_i32(&fields[0]), as_i32(&fields[1]), as_bytes(&fields[2]))
        else {
            continue;
        };
        out.push((w, h, data));
    }
    Some(out)
}

fn as_i32(v: &Value<'_>) -> Option<i32> {
    match v {
        Value::U8(n) => Some(*n as i32),
        Value::I16(n) => Some(*n as i32),
        Value::U16(n) => Some(*n as i32),
        Value::I32(n) => Some(*n),
        Value::U32(n) => i32::try_from(*n).ok(),
        Value::I64(n) => i32::try_from(*n).ok(),
        Value::U64(n) => i32::try_from(*n).ok(),
        _ => None,
    }
}

fn as_bytes(v: &Value<'_>) -> Option<Vec<u8>> {
    match v {
        Value::Array(a) => a
            .iter()
            .map(|x| match x {
                Value::U8(b) => Some(*b),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn signature(raw: &[u8]) -> String {
    let digest = Md5::digest(raw);
    let hex = format!("{digest:x}");
    hex[..12].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: i32, h: i32, a: u8, r: u8, g: u8, b: u8) -> Vec<u8> {
        [a, r, g, b].repeat((w * h) as usize)
    }

    #[test]
    fn real_icon_is_not_blank_and_gets_rgba() {
        let raw = solid(32, 32, 255, 0x07, 0xC1, 0x60);
        let f = classify(&[(32, 32, raw.clone())], 0.01).unwrap();
        assert!(!f.blank);
        assert_eq!(f.w, 32);
        assert_eq!(f.h, 32);
        assert!((f.opaque_ratio - 1.0).abs() < f64::EPSILON);
        // RGBA: R=0x07 G=0xC1 B=0x60 A=255
        assert_eq!(&f.rgba[0..4], &[0x07, 0xC1, 0x60, 0xFF]);
        assert_eq!(f.sig.len(), 12);
    }

    #[test]
    fn transparent_frame_is_blank() {
        let f = classify(&[(16, 16, solid(16, 16, 0, 0, 0, 0))], 0.01).unwrap();
        assert!(f.blank);
        assert_eq!(f.opaque_ratio, 0.0);
    }

    #[test]
    fn picks_largest_pixmap() {
        let small = solid(16, 16, 255, 1, 2, 3);
        let large = solid(64, 64, 255, 4, 5, 6);
        let f = classify(&[(16, 16, small), (64, 64, large)], 0.01).unwrap();
        assert_eq!((f.w, f.h), (64, 64));
        assert_eq!(&f.rgba[0..4], &[4, 5, 6, 255]);
    }

    #[test]
    fn ignores_truncated_or_invalid() {
        assert!(classify(&[], 0.01).is_none());
        assert!(classify(&[(32, 32, vec![0; 10])], 0.01).is_none());
        assert!(classify(&[(0, 10, vec![])], 0.01).is_none());
    }

    #[test]
    fn same_pixels_same_signature() {
        let a = classify(&[(16, 16, solid(16, 16, 255, 1, 2, 3))], 0.01).unwrap();
        let b = classify(&[(16, 16, solid(16, 16, 255, 1, 2, 3))], 0.01).unwrap();
        let c = classify(&[(16, 16, solid(16, 16, 255, 9, 2, 3))], 0.01).unwrap();
        assert_eq!(a.sig, b.sig);
        assert_ne!(a.sig, c.sig);
    }

    #[test]
    fn extracts_from_zbus_value() {
        // 构造 a(iiay)：与 Properties.Get 返回结构一致
        let arr: Vec<(i32, i32, Vec<u8>)> = vec![(32, 32, solid(32, 32, 255, 0x07, 0xC1, 0x60))];
        let value = Value::from(arr);
        let f = classify_value(&value, 0.01).unwrap();
        assert_eq!((f.w, f.h), (32, 32));
        assert!(!f.blank);
    }
}
