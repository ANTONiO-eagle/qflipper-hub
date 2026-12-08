pub mod gui;
pub mod storage;
pub mod system;

use crate::{wire::pb::main::Content, RpcError};
fn ack(parts: Vec<Content>) -> Result<(), RpcError> {
    if matches!(parts.as_slice(), [] | [Content::Empty(_)]) {
        Ok(())
    } else {
        Err(RpcError::Protocol("expected an acknowledgement"))
    }
}
