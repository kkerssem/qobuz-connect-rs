//! Qobuz Connect protobuf messages.
//!
//! The `.proto` files come from [qobuz-proxy](https://github.com/leolobato/qobuz-proxy)
//! (MIT), which took them from the reverse-engineering work in
//! [StreamCore32](https://github.com/tobiasguyer/StreamCore32). Field names
//! mirror the Qobuz web player bundle; prost turns them into snake_case.

#![allow(clippy::all, missing_docs)]

include!(concat!(env!("OUT_DIR"), "/qconnect.rs"));
