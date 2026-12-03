#[allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::restriction,
    dead_code,
    missing_debug_implementations,
    unnameable_types,
    unreachable_pub,
    unused_qualifications,
    rust_2018_idioms,
    non_snake_case,
    non_camel_case_types,
    reason = "prost-generated code"
)]
pub(crate) mod protocol {
    include!(concat!(env!("OUT_DIR"), "/protocol.rs"));
}
