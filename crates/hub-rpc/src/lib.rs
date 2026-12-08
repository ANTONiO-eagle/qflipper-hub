pub mod client;
pub mod framing;
pub mod wrappers;

pub use client::{FlipperRpcClient, RpcClient, RpcError, RpcStreamEvent};

#[allow(clippy::all)]
pub mod wire {
    include!(concat!(env!("OUT_DIR"), "/flipper_rpc.rs"));
}
