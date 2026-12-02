use super::*;

fn context() -> Context {
    Context {
        account: "work".to_owned(),
        message: "sample".to_owned(),
        sender: "sender@example.test".to_owned(),
    }
}

fn plan(default: Action) -> Box<(Policy, Plan)> {
    let policy = Policy {
        default,
        exceptions: vec![],
        revision: "5".to_owned(),
    };
    let resource = Resource {
        id: "test-image".to_owned(),
        origin: "https://images.example.test".to_owned(),
        url: "https://images.example.test/sample.png".to_owned(),
    };
    let plan = Plan {
        html: Some("<img src='cid:test-image'>".to_owned()),
        resources: vec![resource],
        blocked_origins: vec![],
        revision: "5".to_owned(),
    };
    Box::new((policy, plan))
}

#[test]
fn blocked_plan_schedules_nothing_and_revocation_drops_a_late_image() {
    let client = ApiClient::new(crate::net::NetConfig::local()).expect("local fixture client");
    let mut images = Images::default();
    let blocked = images.update(
        Message::Ready(0, Ok(plan(Action::Block))),
        client.clone(),
        context(),
    );
    assert_eq!(blocked.units(), 0);
    let granted = images.update(
        Message::Ready(0, Ok(plan(Action::Allow))),
        client.clone(),
        context(),
    );
    assert_eq!(granted.units(), 1);
    let handle = image::Handle::from_rgba(1, 1, vec![1, 2, 3, 255]);
    let _ = images.update(
        Message::Downloaded(0, "test-image".to_owned(), Ok(handle.clone())),
        client.clone(),
        context(),
    );
    assert_eq!(images.loaded.len(), 1);
    images.clear();
    let _ = images.update(
        Message::Downloaded(0, "test-image".to_owned(), Ok(handle)),
        client,
        context(),
    );
    assert!(images.loaded.is_empty());
    assert_eq!(images.label(), "远程内容已阻止");
}
