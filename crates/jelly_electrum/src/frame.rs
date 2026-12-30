use jelly_net::JsonRpcResponse;
use serde_json::value::RawValue;

pub(crate) const TERMINATOR: u8 = b'\n';

/// A null `result` stays `Some(null)`. Reading it as `None` would make the line look
/// malformed and retire the socket.
pub(crate) type Message = JsonRpcResponse<Box<RawValue>>;

#[derive(Debug)]
pub(crate) enum Frame {
    Single(Message),
    Batch(Vec<Message>),
}

pub(crate) fn parse_frame(line: &[u8]) -> Result<Frame, serde_json::Error> {
    let is_batch = line.iter().find(|byte| !byte.is_ascii_whitespace()) == Some(&b'[');
    if is_batch {
        return serde_json::from_slice(line).map(Frame::Batch);
    }
    serde_json::from_slice(line).map(Frame::Single)
}

pub(crate) fn encode_line(body: &str) -> Vec<u8> {
    let mut line = Vec::with_capacity(body.len() + 1);
    line.extend_from_slice(body.as_bytes());
    line.push(TERMINATOR);
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_batch_line_and_a_single_line_parse_differently() {
        let single = parse_frame(b"{\"id\":1,\"result\":7}").expect("an object");
        assert!(matches!(single, Frame::Single(_)));
        match parse_frame(b" [{\"id\":1,\"result\":7}]").expect("an array") {
            Frame::Batch(items) => assert_eq!(items.len(), 1),
            Frame::Single(_) => panic!("an array is a batch"),
        }
        parse_frame(b"not json").unwrap_err();
    }
}
