//! 엔진의 JsonValue(RapidJSON GenericValue) 읽기
//!
//! 로그의 메모리 덤프로 확인한 구조 (32비트 / 64비트 공통, 값 하나 = 16바이트)
//!   +0x0  u32   size      (객체/배열: 원소 수, 문자열: 길이)
//!   +0x4  u32   capacity
//!   +0x8  ptr   데이터 포인터 (64비트는 아래 48비트만 주소, 위 16비트는 아래 flags와 겹침)
//!   +0xe  u16   flags     (아래 3비트가 종류: 0 null, 1 false, 2 true, 3 객체, 4 배열, 5 문자열, 6 숫자)
//! - 짧은 문자열(13글자 이하)은 포인터 없이 16바이트 안에 직접 들어 있고, +0xd 바이트 = 13 - 길이
//! - 객체 멤버 하나 = 이름 값(16) + 값(16) = 32바이트
//! - 숫자는 +0x0에 i64 / u64 / f64

use std::fmt::Write as _;

use crate::is_readable;

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

const VALUE_SIZE: usize = 16;
const MAX_ITEMS: u32 = 4096;
const MAX_DEPTH: u32 = 32;
const MAX_STR: u32 = 1 << 20;

// RapidJSON flags
const STRING_INLINE_FLAG: u16 = 0x1000;
const DOUBLE_FLAG: u16 = 0x0200;
const UINT64_FLAG: u16 = 0x0100;
const INT64_FLAG: u16 = 0x0080;
const INT_FLAG: u16 = 0x0020;
const UINT_FLAG: u16 = 0x0040;
const SHORT_STRING_MAX: usize = 13;

/// 엔진의 JsonValue 포인터를 읽어 Rust 값으로 만든다. 구조가 이상하면 이유를 담은 Err.
pub unsafe fn from_bw(addr: *const u8) -> Result<Json, String> {
    parse(addr as usize, 0)
}

unsafe fn read<T: Copy>(addr: usize) -> T {
    std::ptr::read_unaligned(addr as *const T)
}

unsafe fn read_ptr(addr: usize) -> usize {
    #[cfg(target_pointer_width = "64")]
    {
        (read::<u64>(addr) & 0x0000_ffff_ffff_ffff) as usize
    }
    #[cfg(target_pointer_width = "32")]
    {
        read::<u32>(addr) as usize
    }
}

unsafe fn parse(addr: usize, depth: u32) -> Result<Json, String> {
    if depth > MAX_DEPTH {
        return Err("too deep".into());
    }
    if !is_readable(addr, VALUE_SIZE) {
        return Err(format!("unreadable value at {:#x}", addr));
    }
    let flags = read::<u16>(addr + 0xe);
    match flags & 7 {
        0 => Ok(Json::Null),
        1 => Ok(Json::Bool(false)),
        2 => Ok(Json::Bool(true)),
        3 => {
            let (count, data) = container(addr, 2 * VALUE_SIZE)?;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let member = data + i * 2 * VALUE_SIZE;
                let name = match parse(member, depth + 1)? {
                    Json::Str(s) => s,
                    other => return Err(format!("object key is not a string: {:?}", other)),
                };
                out.push((name, parse(member + VALUE_SIZE, depth + 1)?));
            }
            Ok(Json::Object(out))
        }
        4 => {
            let (count, data) = container(addr, VALUE_SIZE)?;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                out.push(parse(data + i * VALUE_SIZE, depth + 1)?);
            }
            Ok(Json::Array(out))
        }
        5 => {
            let bytes = if flags & STRING_INLINE_FLAG != 0 {
                let len = SHORT_STRING_MAX.checked_sub(read::<u8>(addr + 0xd) as usize)
                    .ok_or("bad inline string length")?;
                std::slice::from_raw_parts(addr as *const u8, len).to_vec()
            } else {
                let len = read::<u32>(addr);
                if len > MAX_STR {
                    return Err(format!("string too long: {}", len));
                }
                let ptr = read_ptr(addr + 8);
                if len == 0 {
                    Vec::new()
                } else if !is_readable(ptr, len as usize) {
                    return Err(format!("unreadable string at {:#x}", ptr));
                } else {
                    std::slice::from_raw_parts(ptr as *const u8, len as usize).to_vec()
                }
            };
            Ok(Json::Str(String::from_utf8_lossy(&bytes).into_owned()))
        }
        6 => {
            if flags & DOUBLE_FLAG != 0 {
                Ok(Json::Float(read::<f64>(addr)))
            } else if flags & INT64_FLAG != 0 && flags & INT_FLAG == 0 && flags & UINT_FLAG == 0
                && flags & UINT64_FLAG == 0
            {
                Ok(Json::Int(read::<i64>(addr)))
            } else if flags & UINT64_FLAG != 0 && flags & INT64_FLAG == 0 {
                Ok(Json::Uint(read::<u64>(addr)))
            } else {
                Ok(Json::Int(read::<i64>(addr)))
            }
        }
        t => Err(format!("unknown json type {} (flags={:#06x})", t, flags)),
    }
}

/// 객체/배열의 (원소 수, 데이터 주소). 원소 하나 크기 = stride
unsafe fn container(addr: usize, stride: usize) -> Result<(usize, usize), String> {
    let size = read::<u32>(addr);
    let capacity = read::<u32>(addr + 4);
    if size > MAX_ITEMS || size > capacity {
        return Err(format!("bad container size={} capacity={}", size, capacity));
    }
    let data = read_ptr(addr + 8);
    if size != 0 && !is_readable(data, size as usize * stride) {
        return Err(format!("unreadable container data at {:#x}", data));
    }
    Ok((size as usize, data))
}

impl Json {
    /// 객체에서 key의 값
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => members.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// 중첩된 어디에 있든 key를 처음 찾은 값 (위에서부터)
    pub fn find(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Object(members) => {
                if let Some(v) = self.get(key) {
                    return Some(v);
                }
                members.iter().find_map(|(_, v)| v.find(key))
            }
            Json::Array(items) => items.iter().find_map(|v| v.find(key)),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match *self {
            Json::Bool(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match *self {
            Json::Int(v) => Some(v),
            Json::Uint(v) => i64::try_from(v).ok(),
            Json::Float(v) if v.fract() == 0.0 => Some(v as i64),
            Json::Str(ref s) => s.trim().parse().ok(),
            _ => None,
        }
    }

    /// 사람이 읽기 좋게 들여쓴 JSON 문자열
    pub fn pretty(&self, indent: usize) -> String {
        let mut out = String::new();
        self.write_pretty(&mut out, indent, 0);
        out
    }

    fn write_pretty(&self, out: &mut String, indent: usize, level: usize) {
        let pad = |out: &mut String, level: usize| {
            for _ in 0..level * indent {
                out.push(' ');
            }
        };
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Int(v) => { let _ = write!(out, "{}", v); }
            Json::Uint(v) => { let _ = write!(out, "{}", v); }
            Json::Float(v) => { let _ = write!(out, "{}", v); }
            Json::Str(s) => { let _ = write!(out, "{:?}", s); }
            Json::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push_str("[\n");
                for (i, v) in items.iter().enumerate() {
                    pad(out, level + 1);
                    v.write_pretty(out, indent, level + 1);
                    out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                pad(out, level);
                out.push(']');
            }
            Json::Object(members) => {
                if members.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push_str("{\n");
                for (i, (k, v)) in members.iter().enumerate() {
                    pad(out, level + 1);
                    let _ = write!(out, "{:?}: ", k);
                    v.write_pretty(out, indent, level + 1);
                    out.push_str(if i + 1 < members.len() { ",\n" } else { "\n" });
                }
                pad(out, level);
                out.push('}');
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// RapidJSON 값 16바이트를 만든다 (테스트용)
    fn value(size: u32, cap: u32, ptr: usize, flags: u16) -> [u8; 16] {
        let mut v = [0u8; 16];
        v[0..4].copy_from_slice(&size.to_le_bytes());
        v[4..8].copy_from_slice(&cap.to_le_bytes());
        v[8..16].copy_from_slice(&(ptr as u64).to_le_bytes());
        // 64비트: 포인터 위 16비트 자리에 flags
        v[14..16].copy_from_slice(&flags.to_le_bytes());
        v
    }

    fn inline_str(s: &str) -> [u8; 16] {
        let mut v = [0u8; 16];
        v[..s.len()].copy_from_slice(s.as_bytes());
        v[13] = (13 - s.len()) as u8;
        v[14..16].copy_from_slice(&0x1c05u16.to_le_bytes());
        v
    }

    #[test]
    fn parses_request_sub_race() {
        // {"endpoint": "RequestSubRace", "data": {"id": 3, "subRace": "UED"}}
        let long = b"RequestSubRace".to_vec();
        let mut inner = Vec::new();
        inner.extend_from_slice(&inline_str("id"));
        let mut num = [0u8; 16];
        num[0..8].copy_from_slice(&3i64.to_le_bytes());
        num[14..16].copy_from_slice(&0x00b6u16.to_le_bytes());
        inner.extend_from_slice(&num);
        inner.extend_from_slice(&inline_str("subRace"));
        inner.extend_from_slice(&inline_str("UED"));
        let mut outer = Vec::new();
        outer.extend_from_slice(&inline_str("endpoint"));
        outer.extend_from_slice(&value(long.len() as u32, 0, long.as_ptr() as usize, 0x0405));
        outer.extend_from_slice(&inline_str("data"));
        outer.extend_from_slice(&value(2, 2, inner.as_ptr() as usize, 3));
        let root = value(2, 5, outer.as_ptr() as usize, 3);

        let json = unsafe { from_bw(root.as_ptr()) }.unwrap();
        assert_eq!(json.find("endpoint").and_then(|v| v.as_str()), Some("RequestSubRace"));
        assert_eq!(json.find("subRace").and_then(|v| v.as_str()), Some("UED"));
        assert_eq!(json.find("id").and_then(|v| v.as_i64()), Some(3));
        assert!(json.pretty(2).contains("\"subRace\": \"UED\""));
    }

    #[test]
    fn rejects_garbage() {
        let bad = value(100_000, 5, 0x1234, 3);
        assert!(unsafe { from_bw(bad.as_ptr()) }.is_err());
    }
}
