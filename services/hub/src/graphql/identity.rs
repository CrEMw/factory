use async_graphql::Result;
use sha2::{Digest, Sha256};

const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const RFC4648: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const BIGINT_MAX: u128 = i64::MAX as u128;

fn decimal_id(id: &str) -> Option<u128> {
    if id.starts_with('0') || !id.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    id.parse::<i64>().ok().map(|number| number as u128)
}

fn uuid_id(id: &str) -> Option<u128> {
    if id.len() != 36
        || !id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return None;
    }
    u128::from_str_radix(&id.replace('-', ""), 16).ok()
}

fn encode_crockford(mut number: u128) -> String {
    let mut digits = [b'0'; 26];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = CROCKFORD[(number & 31) as usize];
        number >>= 5;
        if number == 0 {
            return digits[start..].iter().copied().map(char::from).collect();
        }
    }
}

fn digit(alphabet: &[u8], byte: u8) -> Option<u128> {
    alphabet
        .iter()
        .position(|&b| b == byte)
        .map(|pos| pos as u128)
}

fn read_base32(id: &[u8], alphabet: &[u8]) -> Option<u128> {
    id.iter().try_fold(0_u128, |number, &byte| {
        number.checked_mul(32)?.checked_add(digit(alphabet, byte)?)
    })
}

fn read_rfc_id(id: &str, width: usize, padding: u32) -> Option<u128> {
    if id.len() != width {
        return None;
    }
    let (&last, prefix) = id.as_bytes().split_last()?;
    let last = digit(RFC4648, last)?;
    if last & ((1 << padding) - 1) != 0 {
        return None;
    }
    // Drop the padding on the final digit before adding it, so even a 128-bit UUID fits.
    read_base32(prefix, RFC4648)?
        .checked_mul(32 >> padding)?
        .checked_add(last >> padding)
}

fn read_rfc_bigint(id: &str) -> Option<u128> {
    read_rfc_id(id, 13, 1).filter(|number| (1..=BIGINT_MAX).contains(number))
}

fn normalize_crockford(id: &str, scoped: bool) -> Option<String> {
    if !id
        .split('-')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    {
        return None;
    }
    let spelling = id.replace('-', "").to_ascii_uppercase();
    // Case, grouping and lookalike aliases must not reinterpret a legacy spelling.
    let reserved = if scoped {
        read_rfc_id(&spelling, 26, 2).is_some()
    } else {
        read_rfc_bigint(&spelling).is_some()
    };
    if reserved {
        return None;
    }
    Some(
        spelling
            .chars()
            .map(|ch| match ch {
                'O' => '0',
                'I' | 'L' => '1',
                _ => ch,
            })
            .collect(),
    )
}

fn encode_bigint(number: u128) -> String {
    let mut encoded = encode_crockford(number);
    if encoded.len() > 1 && encoded.bytes().all(|byte| byte.is_ascii_digit()) {
        encoded.insert(0, '0');
    }
    encoded
}

fn encode_uuid(number: u128) -> String {
    let mut encoded = encode_crockford(number);
    if read_rfc_id(&encoded, 26, 2).is_some() {
        encoded.insert(0, '0');
    }
    encoded
}

fn encode_graph_id(id: &str) -> Result<String> {
    uuid_id(id)
        .map(encode_uuid)
        .or_else(|| decimal_id(id).map(encode_bigint))
        .ok_or_else(|| "Hub returned an invalid node ID".into())
}

fn decode_bigint(id: &str) -> Option<u128> {
    if let Some(number) = decimal_id(id).or_else(|| read_rfc_bigint(id)) {
        return Some(number);
    }
    let normalized = normalize_crockford(id, false)?;
    if normalized.len() > 14 {
        return None;
    }
    let number = read_base32(normalized.as_bytes(), CROCKFORD)?;
    ((1..=BIGINT_MAX).contains(&number) && encode_bigint(number) == normalized).then_some(number)
}

fn decode_uuid(id: &str) -> Option<u128> {
    if let Some(number) = uuid_id(id).or_else(|| read_rfc_id(id, 26, 2)) {
        return Some(number);
    }
    let normalized = normalize_crockford(id, true)?;
    if normalized.len() > 27 {
        return None;
    }
    let number = read_base32(normalized.as_bytes(), CROCKFORD)?;
    (encode_uuid(number) == normalized).then_some(number)
}

pub(super) fn decode_node_id(id: &str, scoped: bool) -> Result<String> {
    if !scoped {
        return decode_bigint(id)
            .map(|number| number.to_string())
            .ok_or_else(|| "Invalid node ID".into());
    }
    let number = decode_uuid(id).ok_or_else(|| async_graphql::Error::new("Invalid node ID"))?;
    let hex = format!("{number:032x}");
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

pub(super) fn decode_edge_id(id: &str) -> Result<String> {
    if id.len() == 21
        && id.starts_with('0')
        && id
            .bytes()
            .all(|byte| CROCKFORD.contains(&byte.to_ascii_uppercase()))
    {
        return Err("Read-only edge IDs cannot be unlinked".into());
    }
    decode_bigint(id)
        .map(|number| number.to_string())
        .ok_or_else(|| "Invalid edge ID".into())
}

pub(super) fn encode_node_id(id: &str) -> Result<String> {
    encode_graph_id(id).map(|encoded| encoded.to_ascii_lowercase())
}

pub(super) fn encode_edge_id(id: &str) -> Result<String> {
    if id.starts_with('[') && id.ends_with(']') {
        let digest = Sha256::digest(id.as_bytes());
        let mut prefix = [0; 16];
        prefix[4..].copy_from_slice(&digest[..12]);
        let encoded = encode_crockford(u128::from_be_bytes(prefix));
        return Ok(format!("0{encoded:0>20}"));
    }
    encode_graph_id(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_ids_preserve_bigint_aliases_and_avoid_decimal_collisions() {
        for (decimal, compact, legacy) in [
            ("10", "a", "AAAAAAAAAAAAU"),
            ("32", "010", "AAAAAAAAAAACA"),
            ("64", "020", "AAAAAAAAAAAEA"),
            ("4346", "47t", "AAAAAAAAAAIPU"),
            ("5998", "5ve", "AAAAAAAAAALW4"),
            ("2677753171990096202", "2aaaaaaaaaaaa", "EUUUUUUUUUUUU"),
            ("9223372036854775807", "7zzzzzzzzzzzz", "P777777777776"),
        ] {
            assert_eq!(encode_node_id(decimal).unwrap(), compact);
            for input in [decimal, compact, &compact.to_ascii_uppercase(), legacy] {
                assert_eq!(decode_node_id(input, false).unwrap(), decimal);
            }
        }
        for (input, decimal) in [("5-ve", "5998"), ("o-lO", "32"), ("I", "1")] {
            assert_eq!(decode_node_id(input, false).unwrap(), decimal);
        }
    }

    #[test]
    fn scoped_node_ids_distinguish_legacy_uuid_spelling() {
        let ambiguous = format!("2{}", "A".repeat(25));
        let crockford = "4a5294a5-294a-5294-a529-4a5294a5294a";
        let legacy = "d0000000-0000-0000-0000-000000000000";
        assert_eq!(
            encode_node_id(crockford).unwrap(),
            format!("0{}", ambiguous.to_ascii_lowercase())
        );
        for id in [
            format!("0{ambiguous}"),
            format!("o-{}", ambiguous.to_ascii_lowercase()),
        ] {
            assert_eq!(decode_node_id(&id, true).unwrap(), crockford);
        }
        assert_eq!(decode_node_id(&ambiguous, true).unwrap(), legacy);
        assert_eq!(
            decode_node_id(&legacy.to_ascii_uppercase(), true).unwrap(),
            legacy
        );
        for (raw, encoded) in [
            ("00000000-0000-0000-0000-000000000000", "0"),
            (
                "ffffffff-ffff-ffff-ffff-ffffffffffff",
                "7zzzzzzzzzzzzzzzzzzzzzzzzz",
            ),
        ] {
            assert_eq!(encode_node_id(raw).unwrap(), encoded);
            assert_eq!(decode_node_id(encoded, true).unwrap(), raw);
        }
    }

    #[test]
    fn invalid_ids_do_not_decode_or_overflow() {
        for id in [
            "0",
            "01",
            "0010",
            "05VE",
            "5ve=",
            "8AAAAAAAAAAAA",
            "P777777777777",
            "i-o",
            "1-0",
            "i-aaaaaaaaaaaa",
            "9223372036854775808",
            "-5ve",
            "5ve-",
            "5--ve",
            "💿",
        ] {
            assert!(decode_node_id(id, false).is_err(), "{id}");
        }
        for id in [
            format!("8{}", "Z".repeat(25)),
            format!("2{}", "a".repeat(25)),
            format!("l-{}", "a".repeat(25)),
            "00000000000000000000000000000000".into(),
        ] {
            assert!(decode_node_id(&id, true).is_err(), "{id}");
        }
        assert!(encode_node_id("9223372036854775808").is_err());
        assert!(encode_node_id("00000000-0000-0000-0000-00000000000-").is_err());
    }

    #[test]
    fn edge_ids_preserve_case_and_derived_identity() {
        assert_eq!(encode_edge_id("5998").unwrap(), "5VE");
        assert_eq!(decode_edge_id("5ve").unwrap(), "5998");
        let derived = encode_edge_id(r#"["has_transcript", "2", "3"]"#).unwrap();
        assert_eq!(derived, "01K1TA4VCV5351A3SHSFX");
        assert_eq!(
            decode_edge_id(&derived.to_ascii_lowercase())
                .unwrap_err()
                .message,
            "Read-only edge IDs cannot be unlinked"
        );
        assert_eq!(
            decode_edge_id("not-an-uuid").unwrap_err().message,
            "Invalid edge ID"
        );
    }
}
