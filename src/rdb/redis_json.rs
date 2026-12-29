//! RedisJSON ReJSON-RL encoding 3 (JSON text) and 4 (CBOR).
//! Object order is not significant. Array order, integer vs floating point,
//! binary64 values and string contents are significant.
use crate::Unsupported;
use anyhow::{Context, Result, bail, ensure};
use ciborium::Value;

pub(super) const MAX_DOCUMENT: usize = 4 << 20;

fn integer(out: &mut Vec<u8>, value: i128) -> Result<()> {
    ensure!(
        (i64::MIN as i128..=u64::MAX as i128).contains(&value),
        "RedisJSON integer outside supported range"
    );
    let signed = value < 0;
    out.push(if signed { b'-' } else { b'+' });
    out.extend((value as u64).to_be_bytes());
    Ok(())
}
fn float(out: &mut Vec<u8>, n: f64) -> Result<()> {
    ensure!(n.is_finite(), "nonfinite RedisJSON float");
    out.push(b'f');
    out.extend(n.to_bits().to_be_bytes());
    Ok(())
}
fn text(out: &mut Vec<u8>, s: &str) {
    out.push(b's');
    out.extend((s.len() as u64).to_be_bytes());
    out.extend(s.as_bytes());
}

fn typed(out: &mut Vec<u8>, tag: u64, bytes: &[u8]) -> Result<()> {
    // RFC 8746 little-endian typed arrays, plus ijson's bfloat16 tag.
    let width = match tag {
        64 | 72 => 1,
        69 | 77 | 84 | 65536 => 2,
        70 | 78 | 85 => 4,
        71 | 79 | 86 => 8,
        _ => bail!(Unsupported("unknown RedisJSON typed array".into())),
    };
    ensure!(
        bytes.len().is_multiple_of(width),
        "partial RedisJSON typed element"
    );
    out.push(b'a');
    out.extend(((bytes.len() / width) as u64).to_be_bytes());
    for b in bytes.chunks_exact(width) {
        let mut word = [0u8; 8];
        word[..width].copy_from_slice(b);
        let raw = u64::from_le_bytes(word);
        match tag {
            64 | 69..=71 => integer(out, raw.into())?,
            72 | 77..=79 => {
                let shift = 64 - width * 8;
                integer(out, (((raw << shift) as i64) >> shift).into())?;
            }
            84 => float(out, half::f16::from_bits(raw as u16).to_f64())?,
            85 => float(out, f32::from_bits(raw as u32).into())?,
            86 => float(out, f64::from_bits(raw))?,
            65536 => float(out, half::bf16::from_bits(raw as u16).to_f64())?,
            _ => unreachable!(),
        }
    }
    Ok(())
}

fn encode(value: Value, out: &mut Vec<u8>, depth: usize) -> Result<()> {
    ensure!(depth <= 96, "RedisJSON nesting exceeds limit");
    match value {
        Value::Null => out.push(b'n'),
        Value::Bool(v) => out.push(if v { b't' } else { b'b' }),
        Value::Integer(v) => integer(out, v.into())?,
        Value::Float(n) => float(out, n)?,
        Value::Text(s) => text(out, &s),
        Value::Array(list) => {
            out.push(b'a');
            out.extend((list.len() as u64).to_be_bytes());
            for item in list {
                encode(item, out, depth + 1)?;
            }
        }
        Value::Map(mut pairs) => {
            ensure!(
                pairs.iter().all(|(k, _)| k.is_text()),
                "non-text RedisJSON key"
            );
            pairs.sort_unstable_by(|a, b| a.0.as_text().cmp(&b.0.as_text()));
            ensure!(
                !pairs.windows(2).any(|w| w[0].0 == w[1].0),
                "duplicate RedisJSON key"
            );
            out.push(b'm');
            out.extend((pairs.len() as u64).to_be_bytes());
            for (k, v) in pairs {
                text(out, k.as_text().context("non-text RedisJSON key")?);
                encode(v, out, depth + 1)?;
            }
        }
        Value::Tag(tag, v) => typed(
            out,
            tag,
            v.as_bytes()
                .context("expected RedisJSON typed array bytes")?,
        )?,
        _ => bail!(Unsupported("unrecognized RedisJSON value".into())),
    }
    Ok(())
}

// serde_json can convert an out-of-range integer to a rounded f64. Refuse
// those tokens before parsing; never use a rounded integer as equality proof.
fn check_numbers(mut data: &[u8]) -> Result<()> {
    while let Some(&first) = data.first() {
        match first {
            b'"' => {
                data = &data[1..];
                while let Some((&c, rest)) = data.split_first() {
                    data = rest;
                    if c == b'"' {
                        break;
                    }
                    if c == b'\\' {
                        data = data.get(1..).context("truncated JSON escape")?;
                    }
                }
            }
            b'-' | b'0'..=b'9' => {
                let n = data
                    .iter()
                    .take_while(|&&v| matches!(v, b'0'..=b'9' | b'.' | b'e' | b'E' | b'-' | b'+'))
                    .count();
                let tok = &data[..n];
                data = &data[n..];
                if !tok.iter().any(|&v| matches!(v, b'.' | b'e' | b'E')) {
                    let token = std::str::from_utf8(tok)?;
                    ensure!(
                        token.parse::<i64>().is_ok() || token.parse::<u64>().is_ok(),
                        "out-of-range JSON integer"
                    );
                }
            }
            _ => data = &data[1..],
        }
    }
    Ok(())
}

pub(super) fn normalize(version: u64, body: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        body.len() <= MAX_DOCUMENT,
        "RedisJSON document exceeds normalization bound"
    );
    let value: Value = match version {
        3 => {
            check_numbers(body)?;
            serde_json::from_slice(body).map_err(|_| anyhow::anyhow!("invalid RedisJSON text"))?
        }
        4 => {
            let mut input = body;
            let v = ciborium::de::from_reader_with_recursion_limit(&mut input, 96)
                .map_err(|_| anyhow::anyhow!("invalid RedisJSON CBOR"))?;
            ensure!(input.is_empty(), "trailing RedisJSON CBOR data");
            v
        }
        _ => bail!(Unsupported("unsupported RedisJSON version".into())),
    };
    let mut out = Vec::new();
    encode(value, &mut out, 0)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn json_and_cbor_ignore_map_order_and_normalize_vectors() {
        let json = br#"{"b":true,"a":[1,256]}"#;
        let cbor = [
            0xa2, 0x61, b'a', 0xd8, 69, 0x44, 1, 0, 0, 1, 0x61, b'b', 0xf5,
        ];
        assert_eq!(normalize(3, json).unwrap(), normalize(4, &cbor).unwrap());
        assert_ne!(
            normalize(3, b"[1,2]").unwrap(),
            normalize(3, b"[2,1]").unwrap()
        );
        assert_ne!(normalize(3, b"1.0").unwrap(), normalize(3, b"1").unwrap());
    }
    #[test]
    fn invalid_documents_do_not_compare_equal() {
        for s in [
            br#"{"x":0,"x":1}"#.as_slice(),
            b"18446744073709551616",
            b"{}{}",
        ] {
            assert!(normalize(3, s).is_err());
        }
        for bytes in [&[0x01, 0x02][..], &[0xd8, 69, 0x41, 1], &[0xa1, 0, 1]] {
            assert!(normalize(4, bytes).is_err());
        }
    }
}
