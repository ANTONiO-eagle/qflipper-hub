use crate::wire::{pb::main::Content, pb_gui as wire};
use crate::{RpcClient, RpcError};
use hub_core::{FlipperKey, InputType};
pub struct GuiRpc<'a>(&'a dyn RpcClient);
impl<'a> GuiRpc<'a> {
    pub fn new(client: &'a dyn RpcClient) -> Self {
        Self(client)
    }
    pub async fn start_screen_stream(&self) -> Result<(), RpcError> {
        super::ack(
            self.0
                .call(Content::GuiStartScreenStreamRequest(
                    wire::StartScreenStreamRequest {},
                ))
                .await?,
        )
    }
    pub async fn stop_screen_stream(&self) -> Result<(), RpcError> {
        super::ack(
            self.0
                .call(Content::GuiStopScreenStreamRequest(
                    wire::StopScreenStreamRequest {},
                ))
                .await?,
        )
    }
    pub async fn send_input(&self, key: FlipperKey, kind: InputType) -> Result<(), RpcError> {
        let key = match key {
            FlipperKey::Up => wire::InputKey::Up,
            FlipperKey::Down => wire::InputKey::Down,
            FlipperKey::Right => wire::InputKey::Right,
            FlipperKey::Left => wire::InputKey::Left,
            FlipperKey::Ok => wire::InputKey::Ok,
            FlipperKey::Back => wire::InputKey::Back,
        };
        let kind = match kind {
            InputType::Press => wire::InputType::Press,
            InputType::Release => wire::InputType::Release,
            InputType::Short => wire::InputType::Short,
            InputType::Long => wire::InputType::Long,
            InputType::Repeat => wire::InputType::Repeat,
        };
        super::ack(
            self.0
                .call(Content::GuiSendInputEventRequest(
                    wire::SendInputEventRequest {
                        key: key as i32,
                        r#type: kind as i32,
                    },
                ))
                .await?,
        )
    }
}
