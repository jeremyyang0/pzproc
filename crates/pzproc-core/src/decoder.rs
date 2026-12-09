use encoding_rs::GB18030;

/// 智能输出解码器：UTF-8 优先，失败时回退 GB18030（兼容 Windows 中文控制台 OEM/GBK 输出）。
#[derive(Debug, Default, Clone)]
pub struct SmartDecoder;

impl SmartDecoder {
    pub fn new() -> Self {
        Self
    }

    /// 将原始字节切片解码为 UTF-8 字符串，避免 Windows 控制台中文乱码。
    pub fn decode(&self, bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            return text.to_owned();
        }
        let (cow, _, had_errors) = GB18030.decode(bytes);
        if !had_errors {
            return cow.into_owned();
        }
        String::from_utf8_lossy(bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf8_and_gbk_cleanly() {
        let decoder = SmartDecoder::new();
        assert_eq!(decoder.decode("测试输出 UTF-8".as_bytes()), "测试输出 UTF-8");

        let (gbk_bytes, _, _) = GB18030.encode("中文控制台日志");
        assert_eq!(decoder.decode(&gbk_bytes), "中文控制台日志");
    }
}
