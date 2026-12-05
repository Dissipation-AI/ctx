//! Reading protobuf without its schema: enough to pull known fields out of Antigravity's records.

/// One field: its number and value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Value<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64(u64),
    Fixed32(u32),
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut r = 0u64;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*i)?;
        *i += 1;
        r |= u64::from(x & 0x7f) << shift;
        if x < 0x80 {
            return Some(r);
        }
    }
    None
}

/// A message's fields in order, or `None` when the bytes aren't a well-formed message.
pub fn parse(b: &[u8]) -> Option<Vec<(u32, Value<'_>)>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let key = varint(b, &mut i)?;
        let (field, wire) = ((key >> 3) as u32, key & 7);
        if field == 0 {
            return None;
        }
        let v = match wire {
            0 => Value::Varint(varint(b, &mut i)?),
            1 => {
                let s = b.get(i..i + 8)?;
                i += 8;
                Value::Fixed64(u64::from_le_bytes(s.try_into().ok()?))
            }
            2 => {
                let n = varint(b, &mut i)? as usize;
                let s = b.get(i..i.checked_add(n)?)?;
                i += n;
                Value::Bytes(s)
            }
            5 => {
                let s = b.get(i..i + 4)?;
                i += 4;
                Value::Fixed32(u32::from_le_bytes(s.try_into().ok()?))
            }
            _ => return None,
        };
        out.push((field, v));
    }
    Some(out)
}

/// Every byte string at a field path (`[20, 7, 1]`), following repeated fields.
pub fn all<'a>(b: &'a [u8], path: &[u32]) -> Vec<&'a [u8]> {
    let Some((first, rest)) = path.split_first() else { return vec![b] };
    let Some(fields) = parse(b) else { return Vec::new() };
    fields
        .into_iter()
        .filter(|(f, _)| f == first)
        .filter_map(|(_, v)| match v {
            Value::Bytes(s) => Some(s),
            _ => None,
        })
        .flat_map(|s| all(s, rest))
        .collect()
}

/// The first byte string at a path, as UTF-8 text.
pub fn text(b: &[u8], path: &[u32]) -> Option<String> {
    all(b, path).into_iter().find_map(|s| std::str::from_utf8(s).ok().map(str::to_string))
}

/// The first varint at a path.
pub fn uint(b: &[u8], path: &[u32]) -> Option<u64> {
    let (last, parents) = path.split_last()?;
    all(b, parents).into_iter().find_map(|m| {
        parse(m)?.into_iter().find_map(|(f, v)| match v {
            Value::Varint(n) if f == *last => Some(n),
            _ => None,
        })
    })
}

/// Field numbers at the top of a message.
pub fn fields(b: &[u8]) -> Vec<u32> {
    parse(b).map(|f| f.into_iter().map(|(n, _)| n).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_fields_are_found() {
        // {1: 15, 20: {7: {1: "id", 2: "run"}, 7: {1: "id2"}}}
        let inner1 = [0x0a, 2, b'i', b'd', 0x12, 3, b'r', b'u', b'n'];
        let inner2 = [0x0a, 3, b'i', b'd', b'2'];
        let mut m20 = vec![0x3a, inner1.len() as u8];
        m20.extend(inner1);
        m20.extend([0x3a, inner2.len() as u8]);
        m20.extend(inner2);
        let mut msg = vec![0x08, 15, 0xa2, 0x01, m20.len() as u8];
        msg.extend(m20);
        assert_eq!(uint(&msg, &[1]), Some(15));
        assert_eq!(text(&msg, &[20, 7, 2]).as_deref(), Some("run"));
        let ids: Vec<&[u8]> = all(&msg, &[20, 7, 1]);
        assert_eq!(ids, vec![&b"id"[..], &b"id2"[..]]);
        assert_eq!(fields(&msg), vec![1, 20]);
        assert!(parse(&[0xff]).is_none());
    }
}
