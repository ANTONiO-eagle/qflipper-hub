use hub_core::action_bus::{
    ActionDispatcher, ActionExecutor, ActionSource, DispatchError, HubAction,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

#[derive(Default)]
struct Counter(AtomicUsize);
#[async_trait::async_trait]
impl ActionExecutor for Counter {
    async fn execute(&self, _: HubAction, _: u64) -> Result<Value, hub_core::HubError> {
        Ok(json!(self.0.fetch_add(1, Ordering::SeqCst) + 1))
    }
}
#[tokio::test]
async fn automation_cannot_confirm_and_human_approval_is_single_use() {
    let backend = Arc::new(Counter::default());
    let bus = ActionDispatcher::new(backend.clone());
    let auto = ActionSource::SystemInternal;
    assert_eq!(
        bus.dispatch(auto.clone(), HubAction::Ping).await.unwrap(),
        json!(1)
    );
    let Err(DispatchError::RequiresConfirmation(id)) = bus
        .dispatch(
            auto.clone(),
            HubAction::Mkdir {
                path: "/ext/a".into(),
            },
        )
        .await
    else {
        panic!("expected gate")
    };
    assert!(matches!(
        bus.decide(auto, &id, true).await,
        Err(DispatchError::NotOperator)
    ));
    assert_eq!(backend.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        bus.decide(ActionSource::Cli, &id, true).await.unwrap(),
        json!(2)
    );
    assert!(matches!(
        bus.decide(ActionSource::Cli, &id, true).await,
        Err(DispatchError::PendingNotFound)
    ));
}
#[tokio::test]
async fn critical_actions_are_gated_even_on_local_cli() {
    let bus = ActionDispatcher::new(Arc::new(Counter::default()));
    let Err(DispatchError::RequiresConfirmation(id)) = bus
        .dispatch(
            ActionSource::Cli,
            HubAction::Delete {
                path: "/int/test".into(),
                recursive: false,
            },
        )
        .await
    else {
        panic!("expected gate")
    };
    assert_eq!(
        bus.decide(ActionSource::FlipCtlUi, &id, false)
            .await
            .unwrap(),
        Value::Null
    );
    assert!(bus.decide(ActionSource::Cli, &id, true).await.is_err());
}
