use std::{sync::Arc, time::Duration};

use claude_agent_sdk::{
    AgentDefinition, AgentTask, ClaudeOptions, Error, Message, PermissionDecision, run_agents,
};
use futures_util::StreamExt;
use tokio::{
    sync::{Semaphore, mpsc},
    time::timeout,
};

#[tokio::test]
async fn agents_run_in_bounded_parallel_sessions_and_fail_independently() {
    let (starts, mut started) = mpsc::unbounded_channel();
    let gate = Arc::new(Semaphore::new(0));
    let permits = gate.clone();
    let options = ClaudeOptions::builder()
        .cli_path(env!("CARGO_BIN_EXE_mock-claude"))
        .env("MOCK_EDGE", "agents")
        .env_remove("MOCK_LOCK")
        .agents(["one", "two"].map(|name| {
            (
                name,
                AgentDefinition::new("test", format!("instructions-{name}")),
            )
        }))
        .can_use_tool(move |request| {
            starts
                .send(request.input["prompt"].as_str().unwrap().to_owned())
                .unwrap();
            let permits = permits.clone();
            async move {
                permits.acquire().await.unwrap().forget();
                PermissionDecision::allow()
            }
        })
        .build();
    let tasks = [
        AgentTask::new("one", "first"),
        AgentTask::new("two", "fail"),
        AgentTask::new("one", "third"),
    ];
    let stream = run_agents(tasks, options, 2).unwrap();
    timeout(Duration::from_secs(10), async {
        let collect = stream.collect::<Vec<_>>();
        let release = async {
            let mut first = [started.recv().await.unwrap(), started.recv().await.unwrap()];
            first.sort();
            assert_eq!(first, ["fail", "first"]);
            assert!(started.try_recv().is_err());
            gate.add_permits(2);
            assert_eq!(started.recv().await.unwrap(), "third");
            gate.add_permits(1);
        };
        let (events, ()) = tokio::join!(collect, release);
        let mut seen = [0; 3];
        for event in events {
            let i = event.index;
            assert_eq!(&*event.agent, ["one", "two", "one"][i]);
            match (i, seen[i], event.message) {
                (1, 0, Err(Error::ProcessExited { code: Some(42) })) => {}
                (0 | 2, 0, Ok(Message::System(status))) => {
                    assert_eq!(status.extra["agent"], "one");
                }
                (0 | 2, 1, Ok(Message::Result(result))) => {
                    assert_eq!(result.result.as_deref(), Some(["first", "", "third"][i]));
                }
                _ => panic!("unexpected message for task {i}"),
            }
            seen[i] += 1;
        }
        assert_eq!(seen, [2, 1, 2]);
    })
    .await
    .expect("parallel agents failed to make progress");
}

#[test]
fn ambiguous_identity_and_zero_concurrency_fail_before_starting_any_task() {
    for options in [
        ClaudeOptions::builder().agent("one"),
        ClaudeOptions::builder().continue_conversation(true),
        ClaudeOptions::builder().resume("earlier"),
        ClaudeOptions::builder().session_id("deddbaa2-8ea5-48e5-8e20-8dea376112d0"),
    ] {
        assert!(matches!(
            run_agents([AgentTask::new("one", "test")], options.build(), 2),
            Err(Error::InvalidOption(_))
        ));
    }
    assert!(matches!(
        run_agents([], ClaudeOptions::default(), 0),
        Err(Error::InvalidOption(_))
    ));
    assert!(matches!(
        run_agents([AgentTask::new(" ", "bad")], ClaudeOptions::default(), 1),
        Err(Error::InvalidOption(_))
    ));
}
