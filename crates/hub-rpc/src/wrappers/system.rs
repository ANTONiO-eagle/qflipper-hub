use crate::wire::{pb::main::Content, pb_system as wire};
use crate::{RpcClient, RpcError};
use std::collections::BTreeMap;
pub struct SystemRpc<'a>(&'a dyn RpcClient);
impl<'a> SystemRpc<'a> {
    pub fn new(client: &'a dyn RpcClient) -> Self {
        Self(client)
    }
    pub async fn ping(&self, data: &[u8]) -> Result<Vec<u8>, RpcError> {
        match self
            .0
            .call(Content::SystemPingRequest(wire::PingRequest {
                data: data.to_vec(),
            }))
            .await?
            .as_slice()
        {
            [Content::SystemPingResponse(p)] if p.data == data => Ok(p.data.clone()),
            _ => Err(RpcError::Protocol("unexpected ping response")),
        }
    }
    pub async fn device_info_map(&self) -> Result<BTreeMap<String, String>, RpcError> {
        self.0
            .call(Content::SystemDeviceInfoRequest(wire::DeviceInfoRequest {}))
            .await?
            .into_iter()
            .map(|r| match r {
                Content::SystemDeviceInfoResponse(m) => Ok((m.key, m.value)),
                _ => Err(RpcError::Protocol("expected device info")),
            })
            .collect()
    }
    pub async fn power_info(&self) -> Result<(u8, bool), RpcError> {
        let mut percent = None;
        let mut charging = false;
        for msg in self
            .0
            .call(Content::SystemPowerInfoRequest(wire::PowerInfoRequest {}))
            .await?
        {
            let Content::SystemPowerInfoResponse(r) = msg else {
                return Err(RpcError::Protocol("expected power info"));
            };
            match r.key.as_str() {
                "charge_level" | "battery_percent" | "battery_gauge_charge" => {
                    percent = r.value.parse::<u8>().ok().filter(|v| *v <= 100)
                }
                "is_charging" | "charge_state" => {
                    charging = matches!(r.value.as_str(), "charging" | "1" | "true")
                }
                _ => {}
            }
        }
        Ok((
            percent.ok_or(RpcError::Protocol("battery level unavailable"))?,
            charging,
        ))
    }
    pub async fn update_request(&self, manifest: &str) -> Result<(), RpcError> {
        let update_manifest =
            hub_core::sanitize_flipper_path(manifest).map_err(|_| RpcError::Path)?;
        match self
            .0
            .call(Content::SystemUpdateRequest(wire::UpdateRequest {
                update_manifest,
            }))
            .await?
            .as_slice()
        {
            [Content::SystemUpdateResponse(r)] if r.code == 0 => Ok(()),
            [Content::SystemUpdateResponse(r)] => Err(RpcError::Status(r.code)),
            _ => Err(RpcError::Protocol("expected update result")),
        }
    }
    pub async fn reboot_update(&self) -> Result<(), RpcError> {
        super::ack(
            self.0
                .call(Content::SystemRebootRequest(wire::RebootRequest {
                    mode: wire::reboot_request::RebootMode::Update as i32,
                }))
                .await?,
        )
    }
}
