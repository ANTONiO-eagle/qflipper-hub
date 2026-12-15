mod app_manager;
mod backup_manager;
mod file_manager;
mod firmware_manager;
mod link;
mod remote_control;
mod runtime;
pub use runtime::Runtime;

impl FromRpc for hub_core::HubError {}
trait FromRpc: Sized {
    fn rpc(err: hub_rpc::RpcError) -> hub_core::HubError {
        hub_core::HubError::Rpc(err.to_string())
    }
}
