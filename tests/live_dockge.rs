use dockge::{Client, Config};

fn env(key: &str) -> Option<String> {
    match std::env::var(key) {
        Ok(v) if !v.is_empty() => Some(v),
        _ => None,
    }
}

#[tokio::test]
async fn lists_stacks_against_live_dockge() {
    let Some(url) = env("DOCKGE_TEST_URL") else {
        eprintln!("skipping: DOCKGE_TEST_URL unset");
        return;
    };
    let user = env("DOCKGE_TEST_USER").unwrap_or_default();
    let pass = env("DOCKGE_TEST_PASS").unwrap_or_default();
    let insecure = env("DOCKGE_TEST_INSECURE").is_some();

    let client = Client::new(Config::new(url, user, pass).insecure(insecure));
    let session = client.connect().await.expect("log in to live dockge");
    let stacks = session
        .list_stacks()
        .await
        .expect("list_stacks against live dockge");

    assert!(
        stacks.is_object(),
        "expected a stackList map, got: {stacks}"
    );
    let obj = stacks.as_object().unwrap();
    eprintln!("live dockge reported {} stack(s):", obj.len());
    for (name, meta) in obj {
        eprintln!("  - {name}: {meta}");
    }

    let global = session
        .global_env()
        .await
        .expect("global_env against live dockge");
    eprintln!("live dockge global.env: {} line(s)", global.lines().count());

    if env("DOCKGE_TEST_LIFECYCLE").is_some() {
        let name = "orca-validate";
        let compose = "services:\n  probe:\n    image: alpine\n    command: [\"sleep\", \"600\"]\n";

        session.stack_action(name, "down").await.ok();
        session.delete_stack(name).await.ok();

        let deployed = session
            .deploy_stack(name, compose, "", true)
            .await
            .expect("deploy_stack");
        eprintln!("CREATE deploy {name} -> {deployed}");
        assert_eq!(
            deployed.get("ok").and_then(|v| v.as_bool()),
            Some(true),
            "deploy should succeed: {deployed}"
        );

        let after = session.list_stacks().await.expect("relist");
        assert!(
            after.as_object().is_some_and(|o| o.contains_key(name)),
            "deployed stack should appear in list: {after}"
        );
        eprintln!(
            "READ back {name}: {}",
            after.get(name).map(|v| v.to_string()).unwrap_or_default()
        );

        let managed = session
            .stack_action(name, "restart")
            .await
            .expect("restart");
        eprintln!("MANAGE restart {name} -> {managed}");
        assert_eq!(
            managed.get("ok").and_then(|v| v.as_bool()),
            Some(true),
            "restart should succeed: {managed}"
        );

        session.stack_action(name, "down").await.ok();
        let deleted = session.delete_stack(name).await.expect("delete");
        eprintln!("CLEANUP delete {name} -> {deleted}");
    }
}
