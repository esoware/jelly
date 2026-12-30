use jelly_core::Rejection;

#[derive(Debug, PartialEq, Eq)]
pub enum BroadcastReply {
    Accepted,
    Refused(Rejection),
}
