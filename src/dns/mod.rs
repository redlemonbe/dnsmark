pub mod response;

pub use response::parse_response;

/// The OPT pseudo-RR a query carries to advertise `bufsize`, DO bit clear (RFC 6891 6.1.2):
/// root name, TYPE = 41, CLASS = the advertised size, TTL = 0 (extended RCODE 0, version 0,
/// no flags), RDLENGTH = 0 - no options.
pub const fn opt_rr(bufsize: u16) -> [u8; 11] {
    [0, 0, 0x29, (bufsize >> 8) as u8, bufsize as u8, 0, 0, 0, 0, 0, 0]
}

/// A query in its own buffer. The callers that frame it (TCP, DoT and DoQ all put a 2-byte
/// length in front of it) use `build_query_into` instead: a query built here and then copied
/// behind its prefix was one allocation and one copy per query.
pub fn build_query(id: u16, name: &str, qtype: u16, edns: Option<u16>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(512);
    build_query_into(&mut buf, id, name, qtype, edns);
    buf
}

/// Append a query to `buf`, whatever is already in it. Same bytes as `build_query`.
/// `edns`: `Some(bufsize)` appends the OPT RR of [`opt_rr`], `None` sends no OPT at all.
pub fn build_query_into(buf: &mut Vec<u8>, id: u16, name: &str, qtype: u16, edns: Option<u16>) {
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&0x0100u16.to_be_bytes()); // flags: RD=1
    buf.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    buf.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    buf.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    buf.extend_from_slice(&(edns.is_some() as u16).to_be_bytes()); // ARCOUNT: the OPT RR, if any
    // QNAME
    let name = name.trim_end_matches('.');
    for label in name.split('.') {
        if label.is_empty() {
            continue;
        }
        let b = label.as_bytes();
        buf.push(b.len() as u8);
        buf.extend_from_slice(b);
    }
    buf.push(0x00); // root label
    buf.extend_from_slice(&qtype.to_be_bytes());
    buf.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    if let Some(bufsize) = edns {
        buf.extend_from_slice(&opt_rr(bufsize));
    }
}

/// A record type by mnemonic, as `TYPE<n>` (RFC 3597) or as a bare number. `None` for
/// anything else: an unknown mnemonic used to be sent, silently, as an A query.
pub fn parse_record_type(s: &str) -> Option<u16> {
    let upper = s.to_ascii_uppercase();
    Some(match upper.as_str() {
        "A" => 1,
        "NS" => 2,
        "CNAME" => 5,
        "SOA" => 6,
        "PTR" => 12,
        "MX" => 15,
        "TXT" => 16,
        "AAAA" => 28,
        "SRV" => 33,
        "NAPTR" => 35,
        "DS" => 43,
        "RRSIG" => 46,
        "NSEC" => 47,
        "DNSKEY" => 48,
        "NSEC3" => 50,
        "TLSA" => 52,
        "CAA" => 257,
        "ANY" => 255,
        "DNAME" => 39,
        "OPENPGPKEY" => 61,
        "SVCB" => 64,
        "HTTPS" => 65,
        "SPF" => 99,
        "URI" => 256,
        "HINFO" => 13,
        "RP" => 17,
        "AFSDB" => 18,
        "SIG" => 24,
        "KEY" => 25,
        "LOC" => 29,
        "KX" => 36,
        "CERT" => 37,
        "APL" => 42,
        "SSHFP" => 44,
        "IPSECKEY" => 45,
        "DHCID" => 49,
        "NSEC3PARAM" => 51,
        "SMIMEA" => 53,
        "HIP" => 55,
        "CDS" => 59,
        "CDNSKEY" => 60,
        "CSYNC" => 62,
        "ZONEMD" => 63,
        "EUI48" => 108,
        "EUI64" => 109,
        "IXFR" => 251,
        "AXFR" => 252,
        other => {
            let digits = other.strip_prefix("TYPE").unwrap_or(other);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) { return None; }
            return digits.parse().ok();
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire form a responder parses, byte for byte (RFC 6891 6.1.2).
    #[test]
    fn the_opt_rr_is_the_wire_form_of_rfc_6891() {
        assert_eq!(opt_rr(4096), [0, 0, 41, 0x10, 0x00, 0, 0, 0, 0, 0, 0]);
        assert_eq!(opt_rr(1232), [0, 0, 41, 0x04, 0xD0, 0, 0, 0, 0, 0, 0]);
    }

    /// TCP, DoT, DoQ and --wire-latency all build their queries here.
    #[test]
    fn a_framed_edns_query_carries_the_opt_rr_behind_its_question() {
        let q = build_query(0x1234, "example.com", 1, Some(1232));
        assert_eq!(u16::from_be_bytes([q[10], q[11]]), 1, "ARCOUNT counts the OPT RR");
        assert_eq!(&q[q.len() - 11..], &opt_rr(1232), "and it is last");
        let plain = build_query(0x1234, "example.com", 1, None);
        assert_eq!(u16::from_be_bytes([plain[10], plain[11]]), 0, "no OPT, no ARCOUNT");
        assert_eq!(q.len(), plain.len() + 11);
        assert_eq!(q[12..plain.len()], plain[12..], "the question is the same question");
    }
}
