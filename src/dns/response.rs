#[derive(Debug, Clone, Copy)]
pub struct ResponseInfo {
    pub id: u16,
    pub rcode: u8,
}

pub fn parse_response(buf: &[u8]) -> Option<ResponseInfo> {
    if buf.len() < 12 {
        return None;
    }
    let id = u16::from_be_bytes([buf[0], buf[1]]);
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    // QR bit must be set (response)
    if flags & 0x8000 == 0 {
        return None;
    }
    let rcode = (flags & 0x000F) as u8;
    Some(ResponseInfo { id, rcode })
}

/// Decodes the 32-hex-digit first label of a reply's question section into
/// `(nonce, index)`, the two halves `WireQueryPool::unique_names` writes.
///
/// `--random` puts one 64-bit run nonce and one 64-bit per-query counter in that
/// label, so a reply carries, in its own question section, which query it answers.
/// Returns `None` for any reply whose question is not that shape, which includes
/// every corpus other than `--random`.
pub fn parse_unique_question(buf: &[u8]) -> Option<(u64, u64)> {
    // 12-byte header, one length byte, then 32 hex digits.
    if buf.len() < 12 + 1 + 32 || buf[12] != 32 {
        return None;
    }
    let mut halves = [0u64; 2];
    for (h, half) in halves.iter_mut().enumerate() {
        let mut v: u64 = 0;
        for i in 0..16 {
            let c = buf[13 + h * 16 + i];
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                b'A'..=b'F' => c - b'A' + 10,
                _ => return None,
            };
            v = (v << 4) | d as u64;
        }
        *half = v;
    }
    Some((halves[0], halves[1]))
}

#[cfg(test)]
mod unique_question_tests {
    use super::*;

    fn question(label: &str) -> Vec<u8> {
        let mut v = vec![0u8; 12];
        v.push(label.len() as u8);
        v.extend_from_slice(label.as_bytes());
        v
    }

    #[test]
    fn the_two_halves_of_the_label_come_back_as_nonce_and_index() {
        let b = question("0123456789abcdeffedcba9876543210");
        assert_eq!(
            parse_unique_question(&b),
            Some((0x0123456789abcdef, 0xfedcba9876543210))
        );
    }

    #[test]
    fn a_label_that_is_not_32_hex_digits_is_refused_rather_than_guessed() {
        assert_eq!(parse_unique_question(&question("example")), None);
        assert_eq!(parse_unique_question(&question("0123456789abcdeffedcba987654321z")), None);
        assert_eq!(parse_unique_question(&[0u8; 12]), None);
    }
}
