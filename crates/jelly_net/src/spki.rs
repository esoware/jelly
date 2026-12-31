use sha2::{Digest as _, Sha256};

const SEQUENCE: u8 = 0x30;
const BIT_STRING: u8 = 0x03;

/// Hashes the whole SPKI element, header included, as HPKP and `curl --pinnedpubkey` do.
pub(crate) fn spki_sha256(certificate: &[u8]) -> Option<[u8; 32]> {
    subject_public_key_info(certificate).map(|spki| Sha256::digest(spki).into())
}

/// webpki refuses version 1 certificates and some other self-signed ones Electrum servers
/// present, so this walks the DER itself.
///
/// ```text
/// Certificate     ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signature }
/// TBSCertificate  ::= SEQUENCE { [0] version OPTIONAL, serialNumber, signature,
///                                issuer, validity, subject, subjectPublicKeyInfo, ... }
/// ```
pub(crate) fn subject_public_key_info(certificate: &[u8]) -> Option<&[u8]> {
    let mut rest = content(content(certificate)?)?;
    if rest.first() == Some(&0xA0) {
        rest = skip(rest)?;
    }
    for _ in 0..5 {
        rest = skip(rest)?;
    }
    element(rest)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PublicKeyParts<'a> {
    pub(crate) algorithm: &'a [u8],
    pub(crate) key: &'a [u8],
}

pub(crate) fn public_key_parts(spki: &[u8]) -> Option<PublicKeyParts<'_>> {
    if spki.first() != Some(&SEQUENCE) {
        return None;
    }
    let fields = content(spki)?;
    if fields.first() != Some(&SEQUENCE) {
        return None;
    }
    let algorithm = content(fields)?;
    let bits = skip(fields)?;
    if bits.first() != Some(&BIT_STRING) || !skip(bits)?.is_empty() {
        return None;
    }
    let (&unused_bits, key) = content(bits)?.split_first()?;
    (unused_bits == 0).then_some(PublicKeyParts { algorithm, key })
}

fn element(input: &[u8]) -> Option<&[u8]> {
    input.get(..header(input)?.end()?)
}

fn content(input: &[u8]) -> Option<&[u8]> {
    let header = header(input)?;
    input.get(header.length..header.end()?)
}

fn skip(input: &[u8]) -> Option<&[u8]> {
    input.get(header(input)?.end()?..)
}

struct Header {
    length: usize,
    content_length: usize,
}

impl Header {
    const fn end(&self) -> Option<usize> {
        self.length.checked_add(self.content_length)
    }
}

fn header(input: &[u8]) -> Option<Header> {
    let first_length_byte = *input.get(1)?;
    if first_length_byte < 0x80 {
        return Some(Header { length: 2, content_length: usize::from(first_length_byte) });
    }
    let count = usize::from(first_length_byte - 0x80);
    if count == 0 || count > 4 {
        return None;
    }
    let bytes = input.get(2..2 + count)?;
    let content_length = bytes.iter().fold(0, |length, byte| length * 256 + usize::from(*byte));
    Some(Header { length: 2 + count, content_length })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn certificate(spki: &[u8], has_version_tag: bool) -> Vec<u8> {
        let mut tbs = Vec::new();
        if has_version_tag {
            tbs.extend_from_slice(&[0xA0, 0x03, 0x02, 0x01, 0x02]);
        }
        for _ in 0..5 {
            tbs.extend_from_slice(&[0x05, 0x00]);
        }
        tbs.extend_from_slice(spki);
        let mut inner = vec![0x30, u8::try_from(tbs.len()).expect("short")];
        inner.extend_from_slice(&tbs);
        inner.extend_from_slice(&[0x05, 0x00, 0x05, 0x00]);
        let mut outer = vec![0x30, u8::try_from(inner.len()).expect("short")];
        outer.extend_from_slice(&inner);
        outer
    }

    #[test]
    fn the_walk_reaches_the_key_with_or_without_a_version_tag() {
        let spki = [0x30, 0x03, 0x02, 0x01, 0x07];
        let expected: [u8; 32] = Sha256::digest(spki).into();
        for has_version_tag in [false, true] {
            assert_eq!(spki_sha256(&certificate(&spki, has_version_tag)), Some(expected));
        }
    }

    #[test]
    fn a_key_splits_into_its_algorithm_and_its_bits() {
        let spki = [0x30, 0x08, 0x30, 0x02, 0x06, 0x00, 0x03, 0x02, 0x00, 0x07];
        let parts = PublicKeyParts { algorithm: &[0x06, 0x00], key: &[0x07] };
        assert_eq!(public_key_parts(&spki), Some(parts));

        for malformed in [
            // Unused bits in the key.
            vec![0x30, 0x08, 0x30, 0x02, 0x06, 0x00, 0x03, 0x02, 0x01, 0x07],
            // An octet string where the bit string belongs.
            vec![0x30, 0x08, 0x30, 0x02, 0x06, 0x00, 0x04, 0x02, 0x00, 0x07],
            // A field after the key.
            vec![0x30, 0x0a, 0x30, 0x02, 0x06, 0x00, 0x03, 0x02, 0x00, 0x07, 0x05, 0x00],
            // No algorithm identifier.
            vec![0x30, 0x04, 0x03, 0x02, 0x00, 0x07],
        ] {
            assert_eq!(public_key_parts(&malformed), None, "{malformed:?}");
        }
    }

    #[test]
    fn malformed_der_is_rejected_rather_than_guessed_at() {
        for input in [
            vec![],
            vec![0x30],
            vec![0x30, 0x82, 0x01],
            vec![0x30, 0x02, 0x30, 0x7f],
            // Five length bytes.
            vec![0x30, 0x85, 0x01, 0x02, 0x03, 0x04, 0x05],
        ] {
            assert_eq!(spki_sha256(&input), None, "{input:?}");
        }
    }
}
