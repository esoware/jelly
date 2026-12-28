use monero_epee::{HEADER, VERSION};

/// A request to one of monerod's binary routes. Each field has a name, a `monero_epee::Type`, and
/// an encoded value.
pub(crate) fn request(fields: &[(&str, u8, &[u8])]) -> Vec<u8> {
    let mut request = HEADER.to_vec();
    request.push(VERSION);
    let field_count = u8::try_from(fields.len()).expect("a handful of fields");
    request.push(field_count << 2);
    for &(name, kind, value) in fields {
        request.push(u8::try_from(name.len()).expect("a short name"));
        request.extend_from_slice(name.as_bytes());
        request.push(kind);
        request.extend_from_slice(value);
    }
    request
}
