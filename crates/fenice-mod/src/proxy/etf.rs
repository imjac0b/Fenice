//! Minimal pure-Rust Erlang External Term Format (ETF) decoder and targeted
//! `resume_gateway_url` rewriter for Discord Gateway frames.

use serde_json::{Map, Number, Value};

const ETF_VERSION: u8 = 131;

const TAG_NEW_FLOAT_EXT: u8 = 70;
const TAG_SMALL_INTEGER_EXT: u8 = 97;
const TAG_INTEGER_EXT: u8 = 98;
const TAG_ATOM_EXT: u8 = 100;
const TAG_SMALL_TUPLE_EXT: u8 = 104;
const TAG_LARGE_TUPLE_EXT: u8 = 105;
const TAG_NIL_EXT: u8 = 106;
const TAG_STRING_EXT: u8 = 107;
const TAG_LIST_EXT: u8 = 108;
const TAG_BINARY_EXT: u8 = 109;
const TAG_SMALL_BIG_EXT: u8 = 110;
const TAG_LARGE_BIG_EXT: u8 = 111;
const TAG_SMALL_ATOM_EXT: u8 = 115;
const TAG_MAP_EXT: u8 = 116;
const TAG_ATOM_UTF8_EXT: u8 = 118;
const TAG_SMALL_ATOM_UTF8_EXT: u8 = 119;

/// Decodes a Discord ETF payload into a `serde_json::Value`.
pub fn decode_etf(data: &[u8]) -> Option<Value> {
    if data.first().copied()? != ETF_VERSION {
        return None;
    }
    let mut pos = 1usize;
    decode_term(data, &mut pos, 0)
}

fn read_u8(data: &[u8], pos: &mut usize) -> Option<u8> {
    let b = *data.get(*pos)?;
    *pos += 1;
    Some(b)
}

fn read_u16(data: &[u8], pos: &mut usize) -> Option<u16> {
    let slice = data.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_u32(data: &[u8], pos: &mut usize) -> Option<u32> {
    let slice = data.get(*pos..*pos + 4)?;
    *pos += 4;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_bytes<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Option<&'a [u8]> {
    let slice = data.get(*pos..*pos + len)?;
    *pos += len;
    Some(slice)
}

fn decode_term(data: &[u8], pos: &mut usize, depth: usize) -> Option<Value> {
    if depth > 64 {
        return None;
    }
    let tag = read_u8(data, pos)?;
    match tag {
        TAG_SMALL_INTEGER_EXT => Some(Value::Number(Number::from(read_u8(data, pos)?))),
        TAG_INTEGER_EXT => {
            let v = read_u32(data, pos)? as i32;
            Some(Value::Number(Number::from(v)))
        }
        TAG_NEW_FLOAT_EXT => {
            let b = read_bytes(data, pos, 8)?;
            let f = f64::from_be_bytes(b.try_into().ok()?);
            Some(Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null))
        }
        TAG_ATOM_EXT | TAG_ATOM_UTF8_EXT => {
            let len = read_u16(data, pos)? as usize;
            let bytes = read_bytes(data, pos, len)?;
            Some(atom_to_value(std::str::from_utf8(bytes).ok()?))
        }
        TAG_SMALL_ATOM_EXT | TAG_SMALL_ATOM_UTF8_EXT => {
            let len = read_u8(data, pos)? as usize;
            let bytes = read_bytes(data, pos, len)?;
            Some(atom_to_value(std::str::from_utf8(bytes).ok()?))
        }
        TAG_NIL_EXT => Some(Value::Array(Vec::new())),
        TAG_STRING_EXT => {
            let len = read_u16(data, pos)? as usize;
            let bytes = read_bytes(data, pos, len)?;
            Some(Value::String(String::from_utf8_lossy(bytes).into_owned()))
        }
        TAG_BINARY_EXT => {
            let len = read_u32(data, pos)? as usize;
            let bytes = read_bytes(data, pos, len)?;
            Some(Value::String(String::from_utf8_lossy(bytes).into_owned()))
        }
        TAG_SMALL_BIG_EXT => {
            let n = read_u8(data, pos)? as usize;
            decode_big_int(data, pos, n)
        }
        TAG_LARGE_BIG_EXT => {
            let n = read_u32(data, pos)? as usize;
            decode_big_int(data, pos, n)
        }
        TAG_LIST_EXT => {
            let len = read_u32(data, pos)? as usize;
            let mut arr = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                arr.push(decode_term(data, pos, depth + 1)?);
            }
            // Proper lists end with NIL_EXT; consume tail regardless.
            let _tail = decode_term(data, pos, depth + 1)?;
            Some(Value::Array(arr))
        }
        TAG_SMALL_TUPLE_EXT => {
            let len = read_u8(data, pos)? as usize;
            let mut arr = Vec::with_capacity(len);
            for _ in 0..len {
                arr.push(decode_term(data, pos, depth + 1)?);
            }
            Some(Value::Array(arr))
        }
        TAG_LARGE_TUPLE_EXT => {
            let len = read_u32(data, pos)? as usize;
            let mut arr = Vec::with_capacity(len.min(1024));
            for _ in 0..len {
                arr.push(decode_term(data, pos, depth + 1)?);
            }
            Some(Value::Array(arr))
        }
        TAG_MAP_EXT => {
            let len = read_u32(data, pos)? as usize;
            let mut map = Map::with_capacity(len.min(256));
            for _ in 0..len {
                let k = decode_term(data, pos, depth + 1)?;
                let v = decode_term(data, pos, depth + 1)?;
                let key_str = match k {
                    Value::String(s) => s,
                    Value::Number(n) => n.to_string(),
                    other => other.to_string(),
                };
                map.insert(key_str, v);
            }
            Some(Value::Object(map))
        }
        _ => None,
    }
}

fn atom_to_value(atom: &str) -> Value {
    match atom {
        "nil" | "null" | "undefined" => Value::Null,
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        other => Value::String(other.to_owned()),
    }
}

fn decode_big_int(data: &[u8], pos: &mut usize, n: usize) -> Option<Value> {
    let sign = read_u8(data, pos)?;
    let digits = read_bytes(data, pos, n)?;
    let mut acc: u128 = 0;
    for (idx, &d) in digits.iter().enumerate().take(16) {
        acc |= (d as u128) << (idx * 8);
    }
    if sign == 0 {
        if let Ok(u) = u64::try_from(acc) {
            return Some(Value::Number(Number::from(u)));
        }
        Some(Value::String(acc.to_string()))
    } else {
        if let Ok(i) = i64::try_from(acc) {
            return Some(Value::Number(Number::from(-i)));
        }
        Some(Value::String(format!("-{acc}")))
    }
}

/// Converts a JSON/ETF snowflake field (integer or string) into a `String`.
pub fn snowflake_to_string(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Surgical in-place replacement of the `resume_gateway_url` binary string inside a raw ETF
/// `READY` payload without re-encoding the rest of the term.
///
/// Returns `(rewritten_bytes, original_url)` if found.
pub fn rewrite_etf_resume_gateway_url(data: &[u8], new_url: &str) -> Option<(Vec<u8>, String)> {
    const KEY: &[u8] = b"resume_gateway_url";
    let mut search = 0usize;
    while let Some(rel) = find_subslice(&data[search..], KEY) {
        let key_start = search + rel;
        let val_start = key_start + KEY.len();
        if data.get(val_start).copied() == Some(TAG_BINARY_EXT) && val_start + 5 <= data.len() {
            let old_len = u32::from_be_bytes([
                data[val_start + 1],
                data[val_start + 2],
                data[val_start + 3],
                data[val_start + 4],
            ]) as usize;
            let str_start = val_start + 5;
            let str_end = str_start + old_len;
            if str_end <= data.len()
                && let Ok(orig) = std::str::from_utf8(&data[str_start..str_end])
                && (orig.starts_with("wss://") || orig.starts_with("ws://"))
            {
                let mut out = Vec::with_capacity(data.len() + new_url.len());
                out.extend_from_slice(&data[..val_start + 1]);
                out.extend_from_slice(&(new_url.len() as u32).to_be_bytes());
                out.extend_from_slice(new_url.as_bytes());
                out.extend_from_slice(&data[str_end..]);
                return Some((out, orig.to_owned()));
            }
        }
        search = key_start + 1;
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_map_and_rewrites_resume_url() {
        // Minimal ETF map: { <<"t">> => 'READY', <<"resume_gateway_url">> => <<"wss://gateway-us-east1-d.discord.gg">> }
        let mut buf = vec![ETF_VERSION, TAG_MAP_EXT];
        buf.extend_from_slice(&2u32.to_be_bytes());
        // key "t"
        buf.push(TAG_BINARY_EXT);
        buf.extend_from_slice(&1u32.to_be_bytes());
        buf.extend_from_slice(b"t");
        // val atom READY
        buf.push(TAG_SMALL_ATOM_UTF8_EXT);
        buf.push(5);
        buf.extend_from_slice(b"READY");
        // key "resume_gateway_url"
        buf.push(TAG_BINARY_EXT);
        buf.extend_from_slice(&18u32.to_be_bytes());
        buf.extend_from_slice(b"resume_gateway_url");
        // val binary
        let orig = b"wss://gateway-us-east1-d.discord.gg";
        buf.push(TAG_BINARY_EXT);
        buf.extend_from_slice(&(orig.len() as u32).to_be_bytes());
        buf.extend_from_slice(orig);

        let val = decode_etf(&buf).expect("decode etf");
        assert_eq!(val["t"], "READY");
        assert_eq!(
            val["resume_gateway_url"],
            "wss://gateway-us-east1-d.discord.gg"
        );

        let (rewritten, extracted) =
            rewrite_etf_resume_gateway_url(&buf, "ws://[::1]:49152/gateway").expect("rewrite");
        assert_eq!(extracted, "wss://gateway-us-east1-d.discord.gg");
        let val2 = decode_etf(&rewritten).expect("decode rewritten");
        assert_eq!(val2["resume_gateway_url"], "ws://[::1]:49152/gateway");
    }
}
