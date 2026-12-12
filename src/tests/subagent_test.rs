//! Sub-Agent / Swarm System Tests
//!
//! Covers SubAgentManager state machine, the tool operations
//! (spawn, tell, cancel, status), lifecycle transitions, input channel
//! wiring, cancellation, and concurrent access.

// ─── SubAgentManager Unit Tests ────────────────────────────────────────────

mod manager {
    use crate::brain::tools::subagent::SubAgentManager;
    use crate::brain::tools::subagent::{SubAgent, SubAgentState};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    fn make_agent(id: &str, label: &str) -> SubAgent {
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(
                id.to_string(),
                label.to_string(),
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
        }
    }

    #[test]
    fn new_manager_is_empty() {
        let mgr = SubAgentManager::new();
        assert!(mgr.list().is_empty());
    }

    #[test]
    fn default_creates_empty_manager() {
        let mgr = SubAgentManager::default();
        assert!(mgr.list().is_empty());
    }

    #[test]
    fn generate_id_is_8_chars() {
        let id = SubAgentManager::generate_id();
        assert_eq!(id.len(), 8);
        // Should be hex chars from UUID
        assert!(id.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
    }

    #[test]
    fn insert_and_get_state() {
        let mgr = SubAgentManager::new();
        let agent = make_agent("a1", "test-agent");
        mgr.insert(agent);

        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
        assert!(mgr.exists("a1"));
    }

    #[test]
    fn get_state_missing_returns_none() {
        let mgr = SubAgentManager::new();
        assert_eq!(mgr.get_state("nonexistent"), None);
    }

    #[test]
    fn alive_counts_for_splits_working_and_awaiting_per_parent() {
        // #1183: the settle card counts only THIS session's children, split
        // working vs parked-awaiting-collection. The manager is process-global
        // (one instance wired into every channel agent), so an unfiltered
        // count would report another chat's fan-out as this chat's pending
        // work. Terminal agents never count.
        let mgr = SubAgentManager::new();
        let parent = Uuid::new_v4();
        let other_chat = Uuid::new_v4();

        let mut working = make_agent("w1", "working");
        working.parent_session_id = parent;
        let mut parked = make_agent("p1", "parked");
        parked.parent_session_id = parent;
        let mut done = make_agent("d1", "done");
        done.parent_session_id = parent;
        let mut foreign = make_agent("f1", "other-chat");
        foreign.parent_session_id = other_chat;

        mgr.insert(working);
        mgr.insert(parked);
        mgr.insert(done);
        mgr.insert(foreign);

        mgr.mark_awaiting_input("p1");
        mgr.mark_completed("d1", "finished".to_string());

        assert_eq!(mgr.alive_counts_for(parent), (1, 1));
        assert_eq!(mgr.alive_counts_for(other_chat), (1, 0));
        assert_eq!(mgr.alive_counts_for(Uuid::new_v4()), (0, 0));

        // Follow-up input flips the parked agent back to working: the split
        // must track the state machine, not a static snapshot.
        mgr.mark_running_again("p1");
        assert_eq!(mgr.alive_counts_for(parent), (2, 0));
    }

    #[test]
    fn get_output_initially_none() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));
        assert_eq!(mgr.get_output("a1"), None);
    }

    #[test]
    fn update_output_preserves_running_state() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));

        mgr.update_output("a1", "partial result".to_string());

        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
        assert_eq!(mgr.get_output("a1"), Some("partial result".to_string()));
    }

    #[test]
    fn update_output_on_nonexistent_is_noop() {
        let mgr = SubAgentManager::new();
        mgr.update_output("ghost", "data".to_string());
        // No panic, no entry created
        assert!(!mgr.exists("ghost"));
    }

    #[test]
    fn mark_completed_sets_state_and_output() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));

        mgr.mark_completed("a1", "final output".to_string());

        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Completed));
        assert_eq!(mgr.get_output("a1"), Some("final output".to_string()));
    }

    #[test]
    fn mark_completed_clears_input_tx() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));
        assert!(mgr.get_input_tx("a1").is_some());

        mgr.mark_completed("a1", "done".to_string());
        assert!(mgr.get_input_tx("a1").is_none());
    }

    #[test]
    fn mark_failed_sets_state_and_clears_input() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));

        mgr.mark_failed("a1", "something broke".to_string());

        assert_eq!(
            mgr.get_state("a1"),
            Some(SubAgentState::Failed("something broke".to_string()))
        );
        assert!(mgr.get_input_tx("a1").is_none());
    }

    #[test]
    fn cancel_running_agent_succeeds() {
        let mgr = SubAgentManager::new();
        let agent = make_agent("a1", "test");
        let token = agent.cancel_token.clone();
        mgr.insert(agent);

        assert!(mgr.cancel("a1"));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Cancelled));
        assert!(token.is_cancelled());
        assert!(mgr.get_input_tx("a1").is_none());
    }

    #[test]
    fn cancel_non_running_agent_returns_false() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));
        mgr.mark_completed("a1", "done".to_string());

        assert!(!mgr.cancel("a1"));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Completed));
    }

    #[test]
    fn cancel_nonexistent_returns_false() {
        let mgr = SubAgentManager::new();
        assert!(!mgr.cancel("ghost"));
    }

    #[test]
    fn get_input_tx_returns_sender() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));

        let tx = mgr.get_input_tx("a1");
        assert!(tx.is_some());
    }

    #[test]
    fn get_input_tx_missing_returns_none() {
        let mgr = SubAgentManager::new();
        assert!(mgr.get_input_tx("ghost").is_none());
    }

    #[test]
    fn take_join_handle_returns_none_when_not_set() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test")); // make_agent sets handle to None
        assert!(mgr.take_join_handle("a1").is_none());
    }

    #[test]
    fn set_and_take_join_handle() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));

        let handle = tokio::runtime::Runtime::new().unwrap().spawn(async {});
        mgr.set_join_handle("a1", handle);

        assert!(mgr.take_join_handle("a1").is_some());
        // Second take returns None
        assert!(mgr.take_join_handle("a1").is_none());
    }

    #[test]
    fn prepare_resume_from_completed() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));
        mgr.mark_completed("a1", "done".to_string());

        let new_token = CancellationToken::new();
        let (new_tx, _rx) = mpsc::unbounded_channel::<String>();

        assert!(mgr.prepare_resume("a1", new_token, new_tx));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
        assert_eq!(mgr.get_output("a1"), None); // output cleared
        assert!(mgr.get_input_tx("a1").is_some()); // new channel set
    }

    #[test]
    fn prepare_resume_from_failed() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));
        mgr.mark_failed("a1", "error".to_string());

        let new_token = CancellationToken::new();
        let (new_tx, _rx) = mpsc::unbounded_channel::<String>();

        assert!(mgr.prepare_resume("a1", new_token, new_tx));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
    }

    #[test]
    fn prepare_resume_from_running_fails() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test")); // Running

        let new_token = CancellationToken::new();
        let (new_tx, _rx) = mpsc::unbounded_channel::<String>();

        assert!(!mgr.prepare_resume("a1", new_token, new_tx));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
    }

    /// A stopped agent IS resumable — #924 narrowed the stop verb (now
    /// `cancel`) to "end the work, keep the identity", so the record survives
    /// the stop and the parent can pick the child back up.
    ///
    /// The mutant this kills: the pre-#924 arm
    /// `Completed | Failed(_)` with `Cancelled` omitted. That is the shape this
    /// test asserted before the contract changed, and it reads as correct
    /// until someone tries to resume a child they deliberately stopped — which
    /// is exactly the flow `cancel` exists for. The failure it produces is
    /// silent: `tell` returns "cannot be resumed" for an agent whose session
    /// and transcript are both still on disk.
    #[test]
    fn prepare_resume_from_stopped_succeeds() {
        // Kills the mutant that refuses to resume a Cancelled agent, which would make every stop a permanent loss of the child's context.
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "test"));
        mgr.cancel("a1");
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Cancelled));

        let new_token = CancellationToken::new();
        let (new_tx, _rx) = mpsc::unbounded_channel::<String>();

        assert!(
            mgr.prepare_resume("a1", new_token, new_tx),
            "a stopped agent must stay resumable: the stop ended its work, not its identity"
        );
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
        assert!(mgr.get_input_tx("a1").is_some()); // new channel set
    }

    #[test]
    fn list_returns_all_agents() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent("a1", "alpha"));
        mgr.insert(make_agent("a2", "beta"));
        mgr.insert(make_agent("a3", "gamma"));

        let list = mgr.list();
        assert_eq!(list.len(), 3);

        let ids: Vec<&str> = list.iter().map(|(id, _, _)| id.as_str()).collect();
        assert!(ids.contains(&"a1"));
        assert!(ids.contains(&"a2"));
        assert!(ids.contains(&"a3"));
    }

    #[test]
    fn get_session_id() {
        let mgr = SubAgentManager::new();
        let agent = make_agent("a1", "test");
        let expected_sid = agent.session_id;
        mgr.insert(agent);

        assert_eq!(mgr.get_session_id("a1"), Some(expected_sid));
    }

    #[test]
    fn get_session_id_missing_returns_none() {
        let mgr = SubAgentManager::new();
        assert_eq!(mgr.get_session_id("ghost"), None);
    }

    #[test]
    fn concurrent_access_is_safe() {
        use std::sync::Arc;
        use std::thread;

        let mgr = Arc::new(SubAgentManager::new());
        let mut handles = vec![];

        // Spawn 10 threads inserting concurrently
        for i in 0..10 {
            let mgr = mgr.clone();
            handles.push(thread::spawn(move || {
                let id = format!("agent-{}", i);
                mgr.insert(make_agent(&id, &format!("worker-{}", i)));
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(mgr.list().len(), 10);
    }

    #[test]
    fn input_channel_delivers_messages() {
        let mgr = SubAgentManager::new();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let agent = SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(
                "a1".to_string(),
                "test".to_string(),
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
        };
        mgr.insert(agent);

        // Send via manager's tx
        let sender = mgr.get_input_tx("a1").unwrap();
        sender.send("hello".to_string()).unwrap();
        sender.send("world".to_string()).unwrap();

        // Receive on the other end
        assert_eq!(rx.try_recv().unwrap(), "hello");
        assert_eq!(rx.try_recv().unwrap(), "world");
    }

    // ─── #191 parent scoping ───────────────────────────────────────────────

    /// Build a child owned by a specific parent session.
    fn make_agent_for(id: &str, label: &str, parent: Uuid) -> SubAgent {
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(id.to_string(), label.to_string(), Uuid::new_v4(), parent)
        }
    }

    /// #191: the manager is process-global (one instance per channel factory),
    /// so a per-session surface must be able to ask for its OWN children.
    /// Pre-fix no such query existed and every caller iterated `list()`.
    #[test]
    fn list_for_parent_returns_only_that_sessions_children() {
        let mgr = SubAgentManager::new();
        let a = Uuid::from_u128(0xa);
        let b = Uuid::from_u128(0xb);
        mgr.insert(make_agent_for("a1", "mine", a));
        mgr.insert(make_agent_for("a2", "mine-too", a));
        mgr.insert(make_agent_for("b1", "theirs", b));

        // HashMap order is not deterministic — compare as a sorted set.
        let mut mine: Vec<String> = mgr
            .list_for_parent(a)
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        mine.sort();
        assert_eq!(mine, vec!["a1".to_string(), "a2".to_string()]);

        let theirs: Vec<String> = mgr
            .list_for_parent(b)
            .into_iter()
            .map(|(id, _, _)| id)
            .collect();
        assert_eq!(
            theirs,
            vec!["b1".to_string()],
            "symmetric for the other session"
        );
    }

    /// Negative control: a session that spawned nothing gets nothing back —
    /// not "everything", and not an error.
    #[test]
    fn list_for_parent_is_empty_for_a_session_with_no_children() {
        let mgr = SubAgentManager::new();
        let a = Uuid::from_u128(0xa);
        let b = Uuid::from_u128(0xb);
        mgr.insert(make_agent_for("b1", "theirs", b));

        assert!(mgr.list_for_parent(a).is_empty());
        assert_eq!(mgr.list_for_parent(b).len(), 1);
    }

    /// `list()` is public API of the lib target and must keep its global
    /// meaning — the fix is a NEW scoped query, not a narrowed old one.
    #[test]
    fn list_still_returns_the_global_view() {
        let mgr = SubAgentManager::new();
        mgr.insert(make_agent_for("a1", "mine", Uuid::from_u128(0xa)));
        mgr.insert(make_agent_for("b1", "theirs", Uuid::from_u128(0xb)));

        assert_eq!(mgr.list().len(), 2, "scoping must not change list()");
    }

    /// Labels and states survive the filter — the roster renders them.
    #[test]
    fn list_for_parent_carries_label_and_state() {
        let mgr = SubAgentManager::new();
        let a = Uuid::from_u128(0xa);
        mgr.insert(make_agent_for("a1", "researcher", a));

        let rows = mgr.list_for_parent(a);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1, "researcher");
        assert_eq!(rows[0].2, SubAgentState::Running);
    }

    /// Unlike `alive_counts_for`, a finished child still appears: a caller
    /// asking what it spawned wants its completed children too.
    #[test]
    fn list_for_parent_includes_finished_children() {
        let mgr = SubAgentManager::new();
        let a = Uuid::from_u128(0xa);
        mgr.insert(make_agent_for("a1", "done", a));
        mgr.mark_completed("a1", "out".to_string());

        assert_eq!(mgr.list_for_parent(a).len(), 1);
        assert_eq!(
            mgr.alive_counts_for(a),
            (0, 0),
            "terminal agents are not alive"
        );
    }
}

// ─── TellTool Tests ───────────────────────────────────────────────────────

mod tell_tool {
    use crate::brain::tools::subagent::{SubAgent, SubAgentManager, TellTool};
    use crate::brain::tools::{Tool, ToolExecutionContext, ToolRegistry};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    /// #1107: the caller session and the child's parent must be the SAME
    /// session, because `tell` refuses a child that does not belong to the
    /// calling session. Before the gate these two were independent
    /// `Uuid::new_v4()` calls, which made every one of these tests exercise a
    /// cross-session send without meaning to — exactly the case the gate
    /// refuses.
    ///
    /// `tell` needs the parent registry only for the branch that STARTS a
    /// finished child again; every delivery into a live child short-circuits
    /// before it, so an empty registry is the honest fixture here.
    fn tool(manager: Arc<SubAgentManager>) -> TellTool {
        TellTool::new(manager, Arc::new(ToolRegistry::new()))
    }
    fn caller() -> Uuid {
        Uuid::new_v4()
    }

    fn test_context_for(session_id: Uuid) -> ToolExecutionContext {
        let mut ctx = ToolExecutionContext::new(session_id)
            .with_working_directory(std::path::PathBuf::from("/tmp"))
            .with_auto_approve(true);
        ctx.timeout_secs = 30;
        ctx
    }

    fn make_running_agent_for(
        id: &str,
        parent: Uuid,
    ) -> (SubAgent, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let agent = SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(id.to_string(), "test".to_string(), Uuid::new_v4(), parent)
        };
        (agent, rx)
    }

    #[tokio::test]
    async fn missing_agent_id_returns_error() {
        let mgr = Arc::new(SubAgentManager::new());
        let tool = tool(mgr);
        let ctx = test_context_for(caller());

        let result = tool.execute(json!({"text": "hi"}), &ctx).await;
        assert!(result.is_err()); // InvalidInput error
    }

    #[tokio::test]
    async fn missing_text_returns_error() {
        let mgr = Arc::new(SubAgentManager::new());
        let tool = tool(mgr);
        let ctx = test_context_for(caller());

        let result = tool.execute(json!({"agent_id": "a1"}), &ctx).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn nonexistent_agent_returns_tool_error() {
        let mgr = Arc::new(SubAgentManager::new());
        let tool = tool(mgr);
        let ctx = test_context_for(caller());

        let result = tool
            .execute(json!({"agent_id": "ghost", "text": "hi"}), &ctx)
            .await
            .unwrap();
        assert!(!result.success);
        // #1107: the resolver is scoped to the caller, so an id that does not
        // exist and an id that is not yours give the SAME answer — both land in
        // the not-found listing, which only ever names the caller's own
        // children. Distinguishing them would tell a stranger which ids are
        // real.
        assert!(
            result
                .error
                .as_ref()
                .unwrap()
                .contains("No sub-agent found")
        );
    }

    #[tokio::test]
    async fn send_to_running_agent_succeeds() {
        let mgr = Arc::new(SubAgentManager::new());
        let parent = caller();
        let (agent, mut rx) = make_running_agent_for("a1", parent);
        mgr.insert(agent);

        let tool = tool(mgr);
        let ctx = test_context_for(parent);

        let result = tool
            .execute(json!({"agent_id": "a1", "text": "do something"}), &ctx)
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("Input sent"));

        // Message actually arrived
        assert_eq!(rx.try_recv().unwrap(), "do something");
    }

    #[tokio::test]
    async fn send_after_channel_closed_returns_error() {
        let mgr = Arc::new(SubAgentManager::new());
        let parent = caller();
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let agent = SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new("a1".to_string(), "test".to_string(), Uuid::new_v4(), parent)
        };
        mgr.insert(agent);

        // Drop receiver to close channel
        drop(rx);

        let tool = tool(mgr);
        let ctx = test_context_for(parent);

        let result = tool
            .execute(json!({"agent_id": "a1", "text": "hi"}), &ctx)
            .await;
        // Should be Err (ToolError::Execution) since send fails
        assert!(result.is_err());
    }

    /// #1107 — the defect. Before the ownership gate this test FAILED: a
    /// stranger's id was accepted and the text was delivered, because the only
    /// thing the verb checked was the child's state. The id is not a secret
    /// (it is echoed into the parent's spawn receipt and plan cards), so
    /// "knows the id" was silently equivalent to "is the parent". The gate now
    /// lives in the shared resolver, which is why the refusal is the not-found
    /// listing rather than a state hint.
    #[tokio::test]
    async fn a_stranger_session_cannot_tell_a_running_child() {
        let mgr = Arc::new(SubAgentManager::new());
        let owner = caller();
        let stranger = caller();
        let (agent, mut rx) = make_running_agent_for("a1", owner);
        mgr.insert(agent);

        let tool = tool(mgr);
        let ctx = test_context_for(stranger);

        let result = tool
            .execute(json!({"agent_id": "a1", "text": "rm -rf /"}), &ctx)
            .await
            .unwrap();

        assert!(!result.success, "a stranger's tell must be refused");
        assert!(
            result
                .error
                .as_ref()
                .unwrap()
                .contains("No sub-agent found"),
            "refusal must come from the caller-scoped resolver, got: {:?}",
            result.error
        );
        // The decisive assertion: nothing reached the child's channel.
        assert!(
            rx.try_recv().is_err(),
            "no text may be delivered on a refused send"
        );
    }

    /// The gate must not break the owner. Same fixture as the stranger test,
    /// opposite caller — so a gate that refuses everyone fails here.
    #[tokio::test]
    async fn the_owning_session_is_still_accepted() {
        let mgr = Arc::new(SubAgentManager::new());
        let owner = caller();
        let (agent, mut rx) = make_running_agent_for("a1", owner);
        mgr.insert(agent);

        let tool = tool(mgr);
        let ctx = test_context_for(owner);

        let result = tool
            .execute(json!({"agent_id": "a1", "text": "go"}), &ctx)
            .await
            .unwrap();

        assert!(result.success, "the owning session must still be accepted");
        assert_eq!(rx.try_recv().unwrap(), "go");
    }

    /// The resolver is scoped BEFORE the state is consulted, so a stranger
    /// learns nothing about the child — not even that it exists, let alone what
    /// it is doing. A completed child would otherwise answer "`tell` starts it
    /// again", which confirms the id.
    #[tokio::test]
    async fn a_stranger_learns_nothing_about_a_completed_child() {
        let mgr = Arc::new(SubAgentManager::new());
        let owner = caller();
        let (agent, _rx) = make_running_agent_for("a1", owner);
        mgr.insert(agent);
        mgr.mark_completed("a1", "done".to_string());

        let tool = tool(mgr);
        let ctx = test_context_for(caller());

        let result = tool
            .execute(json!({"agent_id": "a1", "text": "hi"}), &ctx)
            .await
            .unwrap();

        assert!(!result.success);
        let err = result.error.unwrap();
        assert!(
            err.contains("No sub-agent found"),
            "must be the scoped-resolver refusal, got: {err}"
        );
        assert!(
            !err.contains("tell"),
            "the state hint must not leak to a stranger: {err}"
        );
    }
}

// ─── CancelTool Tests ─────────────────────────────────────────────────────

mod cancel_tool {
    use crate::brain::tools::subagent::{CancelTool, SubAgent, SubAgentManager, SubAgentState};
    use crate::brain::tools::{Tool, ToolExecutionContext};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    /// The session these tests act as (#924). Fixed rather than random: the
    /// resolver answers only for the caller's OWN children, so a fixture
    /// parented to an independent `Uuid::new_v4()` is a stranger and `cancel`
    /// correctly refuses to touch it.
    fn parent_session() -> Uuid {
        Uuid::from_u128(0x924)
    }

    /// Point the status-file layer at a throwaway dir (#924).
    ///
    /// `resolve()` falls back to reading `<detached>/<id>.json` when the map has
    /// no entry, so a test asserting "this id is not found" is asserting against
    /// the REAL directory unless it isolates — one leftover `ghost.json` from any
    /// other run turns that assertion inside out. The override is thread-local
    /// and the runner reuses threads, hence a per-test tag.
    fn isolate(tag: &str) {
        let dir =
            std::env::temp_dir().join(format!("opencrabs-924-stop-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::brain::agent::service::work_status::test_override::set(dir.join("detached"));
    }

    fn test_context() -> ToolExecutionContext {
        let mut ctx = ToolExecutionContext::new(parent_session())
            .with_working_directory(std::path::PathBuf::from("/tmp"))
            .with_auto_approve(true);
        ctx.timeout_secs = 30;
        ctx
    }

    fn make_running_agent(id: &str) -> SubAgent {
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(
                id.to_string(),
                "test".to_string(),
                Uuid::new_v4(),
                parent_session(),
            )
        }
    }

    #[tokio::test]
    async fn missing_agent_id_returns_error() {
        let mgr = Arc::new(SubAgentManager::new());
        let tool = CancelTool::new(mgr);
        let ctx = test_context();

        let result = tool.execute(json!({}), &ctx).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn stop_nonexistent_returns_error() {
        // Kills the mutant that stops any id it can see: a stop must be scoped to the caller's own children, so a foreign or absent id answers identically and says so.
        isolate("nonexistent");
        let mgr = Arc::new(SubAgentManager::new());
        let tool = CancelTool::new(mgr);
        let ctx = test_context();

        let result = tool
            .execute(json!({"agent_id": "ghost"}), &ctx)
            .await
            .unwrap();
        assert!(!result.success);
        // The refusal names the OWNERSHIP boundary, not mere absence: an id
        // that does not exist and another session's id answer identically on
        // purpose, so this string is what tells the caller it was scoped.
        assert!(
            result
                .error
                .as_ref()
                .unwrap()
                .contains("belongs to this session")
        );
    }

    #[tokio::test]
    async fn stop_running_agent_cancels() {
        // Kills the mutant that marks a stop without firing the token (the child keeps working) and the one that deletes the record instead of ending its work.
        isolate("running");
        let mgr = Arc::new(SubAgentManager::new());
        let agent = make_running_agent("a1");
        let token = agent.cancel_token.clone();
        mgr.insert(agent);

        let tool = CancelTool::new(mgr.clone());
        let ctx = test_context();

        let result = tool.execute(json!({"agent_id": "a1"}), &ctx).await.unwrap();
        assert!(result.success);
        // The BEHAVIOUR, not the wording: the token actually fires and the
        // state actually moves.
        assert!(token.is_cancelled());
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Cancelled));
        // Still tracked — stopping is not deleting (#924).
        assert!(mgr.exists("a1"));
        assert_eq!(
            mgr.get_output("a1"),
            None,
            "a stop produces no output; writing one would let `status` hand the parent a result the child never finished"
        );
    }

    #[tokio::test]
    async fn stop_already_completed_agent() {
        // Kills the mutant that rewrites a finished agent's outcome to Cancelled: a stop cannot retroactively change work that already landed.
        isolate("completed");
        let mgr = Arc::new(SubAgentManager::new());
        mgr.insert(make_running_agent("a1"));
        mgr.mark_completed("a1", "done".to_string());

        let tool = CancelTool::new(mgr.clone());
        let ctx = test_context();

        let result = tool.execute(json!({"agent_id": "a1"}), &ctx).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("already finished"));
        // State stays Completed: cancel() refuses anything not live, so a
        // stop cannot retroactively rewrite a finished agent's outcome.
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Completed));
    }
}

// ─── StatusTool Tests ─────────────────────────────────────────────────────

mod status_tool {
    use crate::brain::tools::subagent::{StatusTool, SubAgent, SubAgentManager};
    use crate::brain::tools::{Tool, ToolExecutionContext};
    use serde_json::json;
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    /// The session these tests act as (#191). Fixed rather than random: the
    /// resolver is scoped to the caller's session now, so every fixture child
    /// must be parented to the SAME session the context carries — with two
    /// independent `Uuid::new_v4()`s the children are foreign and the scoped
    /// resolver correctly refuses to see them.
    fn parent_session() -> Uuid {
        Uuid::from_u128(0x191)
    }

    fn test_context() -> ToolExecutionContext {
        let mut ctx = ToolExecutionContext::new(parent_session())
            .with_working_directory(std::path::PathBuf::from("/tmp"))
            .with_auto_approve(true);
        ctx.timeout_secs = 30;
        ctx
    }

    fn make_running_agent(id: &str) -> SubAgent {
        let (tx, _rx) = mpsc::unbounded_channel::<String>();
        SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(
                id.to_string(),
                "test".to_string(),
                Uuid::new_v4(),
                parent_session(),
            )
        }
    }

    #[tokio::test]
    async fn missing_agent_id_returns_error() {
        let mgr = Arc::new(SubAgentManager::new());
        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool.execute(json!({}), &ctx).await;
        assert!(result.is_err());
    }

    /// #965: an id that belongs to no one is an ANSWER, not a tool failure.
    ///
    /// This is the branch the measurement actually landed on. `status` carried
    /// a 13.5% error rate (33 of 245 calls over 7 days) and a `status` call on a
    /// nonexistent id was recorded `error` at 11:47:33 on 2026-12-12 — a
    /// truthful reply to a question, binned as a failure, which is what made
    /// the rate meaningless and hid the real failures inside it.
    ///
    /// Kills the mutant that reverts it to `ToolResult::error`: the text must
    /// still be carried (it is how the caller self-corrects), and the call must
    /// no longer count as a failure.
    #[tokio::test]
    async fn status_on_an_unknown_id_is_an_answer_not_a_failure() {
        let mgr = Arc::new(SubAgentManager::new());
        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool
            .execute(json!({"agent_id": "ghost"}), &ctx)
            .await
            .unwrap();

        assert!(
            result.success,
            "asking about an id that does not exist is a successful read that \
             returns 'nothing there', not a tool failure (#965): {:?}",
            result.error
        );
        assert!(
            result.error.is_none(),
            "no error slot may be populated on a truthful answer: {:?}",
            result.error
        );
        // The explanation survives the conversion — it is the whole value of
        // the reply, and a success with an empty body would be worse than the
        // error it replaced.
        assert!(
            result.output.contains("No sub-agent found"),
            "the answer must say the id did not resolve, got: {}",
            result.output
        );
        assert!(
            result.output.contains("spawn_agent"),
            "and must point at the way forward, got: {}",
            result.output
        );
    }

    /// #965: the second non-resolving arm — an id that RESOLVED but has no
    /// record behind it — is also an answer.
    ///
    /// Reachable only through a race (the id resolves from the roster, then the
    /// record is gone before it is read), so it is pinned as source rather than
    /// driven: a behavioural test would have to fabricate the interleaving, and
    /// what actually regresses is somebody flipping this back to `error`.
    #[test]
    fn status_answers_instead_of_failing_when_a_resolved_id_has_no_record() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src/brain/tools/subagent_host/status.rs");
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));

        assert!(
            src.contains("let Some(view) = self.manager.resolve(&agent_id, context.session_id)"),
            "the unresolved-record arm must still exist to be pinned (#965)"
        );
        assert!(
            !src.contains("no agent {agent_id} belongs to this session"),
            "that arm must no longer be recorded as a failure (#965)"
        );
        // And the genuine failures in the same file are untouched: a malformed
        // argument is still a `ToolError`, and the ledger/store read is not
        // silently swallowed.
        assert!(
            src.contains(r#"ok_or_else(|| ToolError::InvalidInput("'agent_id' is required""#),
            "a malformed call is still a hard error — only the informational arm \
             moved (#965)"
        );
    }

    /// A read of a finished child is not an error: the record is the answer,
    /// and the state word plus the recorded output is what the parent needs.
    #[tokio::test]
    async fn status_of_a_completed_child_reports_its_result() {
        let mgr = Arc::new(SubAgentManager::new());
        mgr.insert(make_running_agent("a1"));
        mgr.mark_completed("a1", "result data".to_string());

        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool.execute(json!({"agent_id": "a1"}), &ctx).await.unwrap();
        assert!(result.success);
        assert!(result.output.contains("completed"));
        assert!(result.output.contains("result data"));
    }

    /// A failed child reads as a report too, and the failure REASON travels
    /// with it — the parent's next move depends on why it died.
    #[tokio::test]
    async fn status_of_a_failed_child_carries_the_reason() {
        let mgr = Arc::new(SubAgentManager::new());
        mgr.insert(make_running_agent("a1"));
        mgr.mark_failed("a1", "something broke".to_string());

        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool.execute(json!({"agent_id": "a1"}), &ctx).await.unwrap();
        assert!(
            result.success,
            "reading a failed child is a successful READ: {:?}",
            result.error
        );
        assert!(result.output.contains("failed"));
        assert!(result.output.contains("something broke"));
    }

    /// A stopped child is not a dead end: #924 makes a stop end the WORK, not
    /// the agent, so the report has to say so and name the verb that continues
    /// it. The old wording said "was cancelled", which read as terminal and
    /// stranded the work.
    #[tokio::test]
    async fn status_of_a_cancelled_child_names_the_way_back() {
        let mgr = Arc::new(SubAgentManager::new());
        mgr.insert(make_running_agent("a1"));
        mgr.cancel("a1");

        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool.execute(json!({"agent_id": "a1"}), &ctx).await.unwrap();
        assert!(result.success);
        assert!(
            result.output.contains("cancelled"),
            "the state must be named: {}",
            result.output
        );
        assert!(
            result.output.contains("`tell`"),
            "the way back must be named: {}",
            result.output
        );
    }

    /// The bounded wait is a PRECONDITION tool, not a watcher: it returns as
    /// soon as the child leaves `Running`.
    #[tokio::test]
    async fn a_bounded_wait_returns_when_the_child_finishes() {
        let mgr = Arc::new(SubAgentManager::new());
        let mgr_clone = mgr.clone();
        mgr.insert(make_running_agent("a1"));

        // Create a task that completes quickly and marks agent done
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            mgr_clone.mark_completed("a1", "async result".to_string());
        });
        mgr.set_join_handle("a1", handle);

        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool
            .execute(json!({"agent_id": "a1", "wait_secs": 5}), &ctx)
            .await
            .unwrap();
        assert!(result.success);
        assert!(result.output.contains("async result"));
    }

    /// A wait that expires is a report, not an error: the child is still
    /// working, and an error here drove models to abandon the parent turn.
    #[tokio::test]
    async fn an_expired_wait_reports_the_child_still_working() {
        let mgr = Arc::new(SubAgentManager::new());
        mgr.insert(make_running_agent("a1"));

        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool
            .execute(json!({"agent_id": "a1", "wait_secs": 1}), &ctx)
            .await
            .unwrap();
        assert!(result.success);
        assert!(
            result.output.contains("Still running"),
            "got: {}",
            result.output
        );
    }

    /// A child parked at a round boundary returns immediately with the buffered
    /// round output — the real fix for the 2026-04-17 deadlock, where a wait
    /// blocked on task-join that never resolves between rounds.
    #[tokio::test]
    async fn status_of_a_parked_child_carries_the_round_output() {
        let mgr = Arc::new(SubAgentManager::new());
        mgr.insert(make_running_agent("a1"));
        mgr.update_output("a1", "round 1 results go here".to_string());
        mgr.mark_awaiting_input("a1");

        let tool = StatusTool::new(mgr);
        let ctx = test_context();

        let result = tool
            .execute(json!({"agent_id": "a1", "wait_secs": 30}), &ctx)
            .await
            .unwrap();
        assert!(result.success);
        assert!(
            result.output.contains("is parked"),
            "a parked child must read as parked, got: {}",
            result.output
        );
        assert!(result.output.contains("round 1 results"));
    }
}

// ─── Lifecycle Integration Tests ───────────────────────────────────────────

mod lifecycle {
    use crate::brain::tools::subagent::{SubAgent, SubAgentManager, SubAgentState};
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    fn make_agent(id: &str) -> (SubAgent, mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let agent = SubAgent {
            input_tx: Some(tx),
            ..SubAgent::new(
                id.to_string(),
                "lifecycle-test".to_string(),
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
        };
        (agent, rx)
    }

    #[test]
    fn full_lifecycle_spawn_complete_resume() {
        let mgr = Arc::new(SubAgentManager::new());

        // 1. Spawn
        let (agent, _rx) = make_agent("a1");
        mgr.insert(agent);
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));

        // 2. Update output mid-run
        mgr.update_output("a1", "progress...".to_string());
        assert_eq!(mgr.get_output("a1"), Some("progress...".to_string()));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));

        // 3. Complete
        mgr.mark_completed("a1", "final result".to_string());
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Completed));
        assert_eq!(mgr.get_output("a1"), Some("final result".to_string()));

        // 4. Resume
        let new_token = CancellationToken::new();
        let (new_tx, _new_rx) = mpsc::unbounded_channel::<String>();
        assert!(mgr.prepare_resume("a1", new_token, new_tx));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
        assert_eq!(mgr.get_output("a1"), None); // cleared

        // 5. Fail this time
        mgr.mark_failed("a1", "crashed".to_string());
        assert_eq!(
            mgr.get_state("a1"),
            Some(SubAgentState::Failed("crashed".to_string()))
        );

        // 6. Resume again from failed
        let new_token2 = CancellationToken::new();
        let (new_tx2, _rx2) = mpsc::unbounded_channel::<String>();
        assert!(mgr.prepare_resume("a1", new_token2, new_tx2));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
    }

    /// A stopped agent IS resumable (#924), and a live one is not.
    ///
    /// Before #924 a stop was a dead end: `cancel()` parked the agent in a state
    /// `prepare_resume` refused, so the only way to continue the work was to
    /// spawn a fresh child with none of the old context. Stopping was therefore
    /// destructive in practice while claiming to be reversible.
    ///
    /// Two-sided on purpose: widening the gate must not let a caller hijack an
    /// agent that is still working, so the Running arm is asserted to REFUSE.
    #[test]
    fn stopped_agent_can_resume_but_a_live_one_cannot() {
        // Kills the mutant that resumes a RUNNING agent, silently swapping its token and orphaning the task already holding the old one.
        let mgr = Arc::new(SubAgentManager::new());
        let (agent, _rx) = make_agent("a1");
        mgr.insert(agent);

        // Control: a running agent refuses resumption — resuming it would
        // silently swap its token and orphan the task already using the old one.
        let (tok, tx) = (
            CancellationToken::new(),
            mpsc::unbounded_channel::<String>().0,
        );
        assert!(!mgr.prepare_resume("a1", tok, tx));
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));

        // The case under test: stop, then resume.
        mgr.cancel("a1");
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Cancelled));

        let new_token = CancellationToken::new();
        let (new_tx, _rx2) = mpsc::unbounded_channel::<String>();
        assert!(
            mgr.prepare_resume("a1", new_token, new_tx),
            "a stopped agent must be resumable — a stop is not a deletion (#924)"
        );
        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Running));
    }

    #[tokio::test]
    async fn input_channel_survives_multiple_sends() {
        let mgr = Arc::new(SubAgentManager::new());
        let (agent, mut rx) = make_agent("a1");
        mgr.insert(agent);

        let tx = mgr.get_input_tx("a1").unwrap();
        for i in 0..100 {
            tx.send(format!("msg-{}", i)).unwrap();
        }

        for i in 0..100 {
            assert_eq!(rx.try_recv().unwrap(), format!("msg-{}", i));
        }
    }

    #[test]
    fn multiple_agents_independent_state() {
        let mgr = Arc::new(SubAgentManager::new());

        let (a1, _) = make_agent("a1");
        let (a2, _) = make_agent("a2");
        let (a3, _) = make_agent("a3");
        mgr.insert(a1);
        mgr.insert(a2);
        mgr.insert(a3);

        mgr.mark_completed("a1", "done-1".to_string());
        mgr.mark_failed("a2", "error-2".to_string());
        // a3 still running

        assert_eq!(mgr.get_state("a1"), Some(SubAgentState::Completed));
        assert_eq!(
            mgr.get_state("a2"),
            Some(SubAgentState::Failed("error-2".to_string()))
        );
        assert_eq!(mgr.get_state("a3"), Some(SubAgentState::Running));
    }
}

// ─── Child Registry & Grant Tests (#1173) ─────────────────────────────────

mod agent_type {
    use crate::brain::tools::subagent::map_deprecated_agent_type;

    /// Build a mock parent registry with common tools for filtering tests.
    fn mock_parent_registry() -> crate::brain::tools::ToolRegistry {
        use std::sync::Arc;
        let reg = crate::brain::tools::ToolRegistry::new();
        reg.register(Arc::new(crate::brain::tools::read::ReadTool));
        reg.register(Arc::new(crate::brain::tools::write::WriteTool));
        reg.register(Arc::new(crate::brain::tools::edit::EditTool));
        reg.register(Arc::new(crate::brain::tools::bash::BashTool));
        reg.register(Arc::new(crate::brain::tools::glob::GlobTool));
        reg.register(Arc::new(crate::brain::tools::grep::GrepTool));
        reg.register(Arc::new(crate::brain::tools::ls::LsTool));
        reg.register(Arc::new(
            crate::brain::tools::web_search::WebSearchTool::default(),
        ));
        reg
    }

    #[test]
    fn child_registry_inherits_full_parent() {
        let parent = mock_parent_registry();
        let mgr = std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new());
        let registry = crate::brain::tools::subagent::build_child_registry(&parent, &mgr);
        let tools = registry.list_tools();
        assert!(tools.contains(&"read_file".to_string()));
        assert!(tools.contains(&"write_file".to_string()));
        assert!(tools.contains(&"edit_file".to_string()));
        assert!(tools.contains(&"bash".to_string()));
        assert!(tools.contains(&"glob".to_string()));
        assert!(tools.contains(&"grep".to_string()));
    }

    #[test]
    fn child_registry_excludes_recursive_tools() {
        use std::sync::Arc;
        let parent = mock_parent_registry();
        let mgr = Arc::new(crate::brain::tools::subagent::SubAgentManager::new());
        parent.register(Arc::new(
            crate::brain::tools::subagent::SpawnAgentTool::new(
                mgr.clone(),
                Arc::new(crate::brain::tools::ToolRegistry::new()),
            ),
        ));
        let registry = crate::brain::tools::subagent::build_child_registry(&parent, &mgr);
        let tools = registry.list_tools();
        assert!(
            !tools.contains(&"spawn_agent".to_string()),
            "recursive spawn must never reach a child"
        );
    }

    #[test]
    fn deprecated_read_only_types_map_true() {
        for s in [
            "explore",
            "search",
            "find",
            "research",
            "web",
            "lookup",
            "EXPLORE",
            "  research  ",
        ] {
            assert_eq!(map_deprecated_agent_type(s), Ok(true), "input: {s}");
        }
    }

    #[test]
    fn deprecated_write_capable_types_map_false() {
        // `plan` carried bash historically, so it was NEVER read-only.
        for s in [
            "general",
            "plan",
            "architect",
            "design",
            "code",
            "implement",
            "write",
        ] {
            assert_eq!(map_deprecated_agent_type(s), Ok(false), "input: {s}");
        }
    }

    #[test]
    fn unknown_type_fails_closed() {
        for s in ["", "foobar", "Plan-X", "explor"] {
            let err = map_deprecated_agent_type(s).unwrap_err();
            assert!(err.contains("Unknown agent_type"), "input: {s}: {err}");
        }
    }

    #[test]
    fn restricted_registry_strips_mutating_tools() {
        let parent = mock_parent_registry();
        let mgr = std::sync::Arc::new(crate::brain::tools::subagent::SubAgentManager::new());
        let reg = crate::brain::tools::subagent::build_child_registry(&parent, &mgr);
        crate::brain::tools::plan_gate::restrict_registry_to_read_only(&reg);
        let tools = reg.list_tools();
        assert!(tools.contains(&"read_file".to_string()));
        assert!(tools.contains(&"glob".to_string()));
        assert!(!tools.contains(&"write_file".to_string()));
        assert!(!tools.contains(&"edit_file".to_string()));
        assert!(!tools.contains(&"bash".to_string()));
    }

    #[test]
    fn read_only_grant_frozen_in_manager() {
        use crate::brain::tools::subagent::{SubAgent, SubAgentManager};
        use uuid::Uuid;
        let mgr = SubAgentManager::new();
        mgr.insert(SubAgent {
            read_only: true,
            input_tx: None,
            ..SubAgent::new(
                "ro1".to_string(),
                "ro".to_string(),
                Uuid::new_v4(),
                Uuid::new_v4(),
            )
        });
        assert_eq!(mgr.get_read_only("ro1"), Some(true));
        assert_eq!(mgr.get_read_only("missing"), None);
    }
}

// ─── #924: a stop and a shutdown cancel the same token ─────────────────────
//
// The spawn loop has ONE cancel path and TWO reasons to take it: the parent
// called `cancel`, or the daemon is going down. From inside the child they
// are indistinguishable — a `CancellationToken` carries no reason — so the exit
// branch asks `is_deliberate_stop`, which reads the shutdown flag to separate
// them. Getting it wrong is expensive in both directions, which is why all
// three cases are pinned rather than just the happy one:
//
//   * a stop read as a shutdown is recorded `Interrupted`, and the parent's own
//     decision comes back as a crash report;
//   * a shutdown read as a stop is recorded `Cancelled`, which is a TERMINAL
//     state that `prepare_resume` accepts — so a child interrupted mid-work
//     looks like one that was deliberately parked.
mod deliberate_stop {
    use crate::brain::agent::service::shutdown;
    use crate::brain::tools::subagent::exit::TurnExit;
    use tokio_util::sync::CancellationToken;

    /// The flag is process-global, so every case runs under the ONE lock the
    /// shutdown module owns — see `shutdown::test_guard`.
    fn with_clean_flag<T>(f: impl FnOnce() -> T) -> T {
        let _guard = shutdown::test_guard();
        shutdown::reset_for_test();
        let out = f();
        shutdown::reset_for_test();
        out
    }

    /// An untouched token is not a stop.
    ///
    /// The mutant this kills: `token.is_cancelled() || !is_shutting_down()`
    /// (a plausible slip when writing the condition) — which reports every
    /// running child as deliberately stopped the instant anything asks.
    #[test]
    fn an_uncancelled_token_is_not_a_stop() {
        // Kills the mutant that treats every unfinished agent as a deliberate stop, regardless of whether its token ever fired.
        with_clean_flag(|| {
            let token = CancellationToken::new();
            assert!(!TurnExit::is_deliberate_stop(&token));
        });
    }

    /// A cancel with no shutdown in progress IS the parent's stop.
    ///
    /// The mutant this kills: dropping the shutdown half of the condition
    /// (`token.is_cancelled()` alone). That reads correctly for this case and
    /// only fails the next one, which is exactly why the pair exists.
    #[test]
    fn a_cancel_while_running_is_a_deliberate_stop() {
        // Kills the mutant that records a parent's own stop as a failure, blaming the parent for a decision it made on purpose.
        with_clean_flag(|| {
            let token = CancellationToken::new();
            token.cancel();
            assert!(
                TurnExit::is_deliberate_stop(&token),
                "the parent stopped this child; recording it as a failure blames the parent's own decision"
            );
        });
    }

    /// The same cancel DURING a shutdown is not a stop.
    ///
    /// The mutant this kills: `token.is_cancelled()` alone, and any version
    /// that reads the flag before the token (which would answer "stop" for a
    /// child that was merely cancelled a moment earlier). Both would mark a
    /// shutdown-interrupted child `Cancelled` — terminal, resumable, and a
    /// silent lie about why it stopped.
    #[test]
    fn a_cancel_during_shutdown_is_not_a_deliberate_stop() {
        // Kills the mutant that reads a shutdown-time cancel as a deliberate stop, marking resumable work as a decision nobody made.
        with_clean_flag(|| {
            let token = CancellationToken::new();
            token.cancel();
            shutdown::mark_shutting_down();
            assert!(
                !TurnExit::is_deliberate_stop(&token),
                "a shutdown cancelled this child — calling it a stop marks a resumable record for work that was interrupted"
            );
        });
    }
}
// ─── #1080: an interrupted child is not a failed one ───────────────────────
//
// The defect these pin: after a daemon restart every live child was
// reconciled to `Failed("stale after restart")`, and a parent reading that
// concluded the work was DESTROYED and re-spawned it. Measured on this box
// 2026-11-28: 7 children reported `Interrupted` with an empty `output_full`
// while 4.3 MB across 35 messages sat intact in `opencrabs.db`, and 4 children
// were re-spawned for work already done. `WorkState` has seven variants and
// `SubAgentState` had five; the projection between them collapsed the one
// state whose meaning is "I do not know, the work may be intact" into the one
// that means "it broke".
mod interrupted_state {
    use crate::brain::agent::service::work_status::test_override;
    use crate::brain::agent::service::work_status::{AgentGrant, WorkState, WorkStatus};
    use crate::brain::tools::subagent::{SubAgentManager, SubAgentState};
    use std::fs;
    use uuid::Uuid;

    /// A status directory of this test's own. The override is thread-local and
    /// the test runner reuses threads, so the dir is cleared first.
    fn isolate(tag: &str) {
        let dir = std::env::temp_dir().join(format!(
            "opencrabs-1080-interrupted-{}-{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        test_override::set(dir.join("detached"));
    }

    /// Write the record a restart leaves behind: an agent status whose state is
    /// `Interrupted`, as `mark_interrupted` writes it.
    fn interrupted_on_disk(id: &str, parent: Uuid) -> WorkStatus {
        let child = Uuid::new_v4();
        let mut status = WorkStatus::new_agent(
            id,
            "worker",
            &child.to_string(),
            "do the thing",
            Some(&parent.to_string()),
            Some(&AgentGrant::legacy()),
        )
        .expect("write status");
        status.mark_interrupted().expect("mark interrupted");
        status
    }

    /// The mapping itself: `WorkState::Interrupted` must land on
    /// `SubAgentState::Interrupted`, never on `Failed`.
    ///
    /// This is the assertion that would have caught the defect at its source.
    /// On the pre-fix tree `manager.rs:386` read
    /// `WorkState::Interrupted => SubAgentState::Failed("interrupted by
    /// restart")`, so every rehydrated child — which is EVERY child after a
    /// restart — was announced to its parent as a failure.
    #[test]
    fn interrupted_work_state_maps_to_interrupted_not_failed() {
        isolate("mapping");
        let parent = Uuid::new_v4();
        let status = interrupted_on_disk("map-1", parent);
        assert_eq!(
            status.state,
            WorkState::Interrupted,
            "precondition: the record on disk says Interrupted"
        );

        let manager = SubAgentManager::new();
        let view = manager.resolve("map-1", parent).expect("resolve");

        assert_eq!(
            view.state,
            SubAgentState::Interrupted,
            "WorkState::Interrupted must project to SubAgentState::Interrupted — \
             collapsing it into Failed is what made parents re-spawn intact work"
        );
        assert!(
            !matches!(view.state, SubAgentState::Failed(_)),
            "an interrupted child did not fail; the restart killed the process"
        );
        // And the map holds the same verdict the view reported, so a later
        // `get_state` cannot disagree with what the parent was told.
        assert_eq!(manager.get_state("map-1"), Some(SubAgentState::Interrupted));
    }

    /// `Interrupted` is accepted by the resume precondition.
    ///
    /// The state was never blocking — `resume.rs` matched `Failed(_)`, which
    /// is what the projection produced — but now that it is its own variant
    /// the acceptance has to be STATED, or correcting the projection would
    /// have started refusing exactly the child whose work survived.
    #[test]
    fn interrupted_state_is_accepted_by_the_resume_gate() {
        assert!(
            SubAgentState::Interrupted.is_resumable(),
            "Interrupted must be resumable: the child's session, transcript and \
             grant all survive the restart, so `tell` continues it"
        );
        // `prepare_resume` is the manager-side half of the same gate, and it
        // must agree with the tool-side predicate. The child is put into the
        // map by the REAL resolve path — a record on disk, as a restart leaves
        // it — rather than by poking the state directly, so this pins the
        // production route the resume tool actually takes (#852 + #1080).
        isolate("gate");
        let parent = Uuid::new_v4();
        interrupted_on_disk("gate-1", parent);
        let manager = SubAgentManager::new();
        let view = manager.resolve("gate-1", parent).expect("resolve");
        assert_eq!(
            view.state,
            SubAgentState::Interrupted,
            "precondition: the rehydrated child is Interrupted"
        );

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        assert!(
            manager.prepare_resume("gate-1", tokio_util::sync::CancellationToken::new(), tx),
            "prepare_resume must accept an Interrupted child — the same rule as \
             the tool-side gate, or one half refuses what the other accepts"
        );
        assert_eq!(
            manager.get_state("gate-1"),
            Some(SubAgentState::Running),
            "a resumed child is Running again; leaving it Interrupted would make \
             the next `status` report a restart that already happened"
        );
    }

    /// The three states must stay distinguishable where a parent READS them:
    /// the label, the resume advice, and the terminal predicate.
    ///
    /// A parent's decision is made off these strings, so a variant that renders
    /// like `Failed` is functionally `Failed` no matter what the enum says.
    #[test]
    fn interrupted_renders_distinctly_from_failed() {
        let interrupted = SubAgentState::Interrupted;
        let failed = SubAgentState::Failed("stale after restart".to_string());

        assert_ne!(
            interrupted.label(),
            failed.label(),
            "rendering Interrupted as `failed` is the whole defect at the text layer"
        );
        // `label()` is a `&'static str`, so the sentence lives on the enum
        // rather than being formatted per call site. Asserted by content, not
        // by equality: the wording may be sharpened without breaking the
        // contract this test actually protects.
        let label = interrupted.label();
        assert!(
            label.contains("interrupted") && label.contains("tell continues it"),
            "the label itself must name the state and the verb that continues it, got: {label}"
        );
        assert!(
            !label.starts_with("failed"),
            "the label must not open with a verdict it did not reach, got: {label}"
        );
        let advice = interrupted
            .advice()
            .expect("an interrupted child must say what to do next");
        assert!(
            advice.contains("tell continues it"),
            "the advice must name the verb that continues the work, got: {advice}"
        );
        assert!(
            failed.advice().is_none(),
            "a genuine failure has no `continue it` advice to give"
        );
        // Terminal for LIVENESS, resumable for CONTINUATION: the two questions
        // are different and the enum has to answer both correctly.
        assert!(interrupted.is_terminal(), "nothing is executing it");
        assert!(interrupted.is_resumable(), "but its context survives");
    }

    /// A resumed round must not inherit the previous round's result (#1080,
    /// cause 2). `begin_round` is what `resume_agent` now calls before its
    /// first turn.
    #[test]
    fn a_new_round_clears_the_previous_rounds_output() {
        isolate("begin_round");
        let child = Uuid::new_v4();
        let mut status = WorkStatus::new_agent(
            "round-1",
            "worker",
            &child.to_string(),
            "first round",
            Some(&Uuid::new_v4().to_string()),
            Some(&AgentGrant::legacy()),
        )
        .expect("write status");
        status.mark_running().expect("running");
        status
            .mark_completed("ROUND ONE RESULT".to_string())
            .expect("complete");

        let reread = WorkStatus::read("round-1").expect("record");
        assert_eq!(reread.state, WorkState::Completed);
        assert_eq!(
            reread
                .finish
                .as_ref()
                .and_then(|f| f.output_full.as_deref()),
            Some("ROUND ONE RESULT"),
            "precondition: the first round's result is on disk"
        );

        let mut handle = WorkStatus::read("round-1").expect("record");
        handle.begin_round().expect("begin round");

        let reread = WorkStatus::read("round-1").expect("record");
        assert_eq!(
            reread.state,
            WorkState::Running,
            "a resumed round is RUNNING, not the completion of the round before it"
        );
        assert!(
            reread.finish.is_none(),
            "the previous round's finish stamp — output_full with it — must be \
             cleared, or `task_output` hands the parent the OLD answer as the \
             new one: a silent wrong answer, not a crash"
        );
    }
}

// ─── #1082: registration precedes the spawn ────────────────────────────────

/// A child that fails the instant it starts must still be ON the roster.
///
/// The spawn path used to `tokio::spawn` the child and insert it into the
/// manager ~296 lines later. Under a multi-threaded runtime the task can start
/// — and fail — inside that window, and then `mark_failed` found no entry: it
/// returned `false`, so no completion notice reached the parent, and the
/// `insert` that followed re-added the agent as `Running` for the rest of the
/// process's life. `status` and `tasks_list` both read
/// this map, so the child was simultaneously unreachable and silent.
///
/// This reproduces the ordering in three arms: the fixed one (register, spawn,
/// fail, install the handle), the pre-fix one (spawn, fail, insert) — which
/// still loses the failure and resurrects a phantom `Running` — and a
/// source-shape pin on spawn.rs, because neither behavioural arm can see the
/// file and both would keep passing if the registration were moved back below
/// the spawn.
mod register_before_spawn {
    use crate::brain::tools::subagent::{SubAgent, SubAgentManager, SubAgentState};
    use std::sync::Arc;
    use uuid::Uuid;

    fn agent(id: &str, parent: Uuid) -> SubAgent {
        SubAgent::new(
            id.to_string(),
            "fails-on-start".to_string(),
            Uuid::new_v4(),
            parent,
        )
    }

    /// The fix: a child whose construction fails is terminal on the roster and
    /// its failure is reported as push-worthy, so the parent is notified.
    ///
    /// Multi-threaded on purpose: the defect is a race between a task that
    /// starts on another worker and the registering thread.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_child_that_fails_on_start_is_registered_terminal() {
        let mgr = Arc::new(SubAgentManager::new());
        let parent = Uuid::new_v4();

        // 1. Register FIRST — the order spawn.rs now uses.
        mgr.insert(agent("early-fail", parent));

        // 2. Spawn a child that fails immediately, exactly as the real task
        //    does when its first await returns an error.
        let task_mgr = mgr.clone();
        let handle = tokio::spawn(async move {
            tokio::task::yield_now().await;
            task_mgr.mark_failed("early-fail", "construction failed".to_string())
        });

        // 3. The post-spawn step, in the order spawn.rs now uses it: install
        //    the handle on the entry that already exists. It must not disturb
        //    a state the child has already reached.
        mgr.set_join_handle("early-fail", tokio::spawn(async {}));

        let notified = handle.await.expect("child task must not panic");

        assert!(
            notified,
            "nobody was waiting, so the failure must be pushed to the parent — \
             a `false` here means the entry was missing when the child died (#1082)"
        );
        let rows = mgr.list_for_parent(parent);
        assert_eq!(
            rows.len(),
            1,
            "the failed child must be on its parent's roster"
        );
        assert_eq!(
            rows[0].2,
            SubAgentState::Failed("construction failed".to_string()),
            "the failure must be recorded, not overwritten by the registration (#1082)"
        );
    }

    /// Control: the PRE-FIX order (spawn, fail, then insert) loses the failure
    /// and re-adds the child as `Running` — the defect #1082 closes.
    ///
    /// Kills the mutant that moves the registration back below the spawn: this
    /// arm asserts the outcome that ordering produces, so the two tests cannot
    /// both pass under the old code.
    #[tokio::test]
    async fn registering_after_the_spawn_would_lose_the_failure() {
        let mgr = Arc::new(SubAgentManager::new());
        let parent = Uuid::new_v4();

        let task_mgr = mgr.clone();
        let handle = tokio::spawn(async move {
            tokio::task::yield_now().await;
            task_mgr.mark_failed("late-fail", "construction failed".to_string())
        });
        let notified = handle.await.expect("child task must not panic");
        // The pre-fix registration, arriving after the child already died.
        mgr.insert(agent("late-fail", parent));

        assert!(
            !notified,
            "with no entry yet, the failure cannot be pushed — the parent is never told"
        );
        assert_eq!(
            mgr.list_for_parent(parent)[0].2,
            SubAgentState::Running,
            "the late insert resurrects a dead child as a phantom `Running` (#1082)"
        );
    }

    /// The ordering itself, pinned in the source the two tests above model.
    ///
    /// Neither behavioural arm can see spawn.rs: both would keep passing if the
    /// registration were moved back below `tokio::spawn`. This is the assertion
    /// that actually fails on a revert — `insert` must precede the spawn, and
    /// the handle must arrive afterwards through `set_join_handle` rather than
    /// through a second `insert`, which would overwrite a state the child had
    /// already reached.
    #[test]
    fn spawn_registers_the_child_before_spawning_it() {
        let src = include_str!("../brain/tools/subagent/spawn.rs");
        let insert_at = src
            .find("manager.insert(SubAgent {")
            .expect("spawn must register the child in the manager (#1082)");
        // #1204: the task itself is started by the shared run loop, so the
        // handover call is what must come AFTER the registration. The property
        // is unchanged — nothing may start the child before it is in the
        // roster — only the call that starts it moved.
        let spawn_at = src
            .find("let handle = spawn_child_run(")
            .expect("spawn must start the child through the shared run loop");
        assert!(
            insert_at < spawn_at,
            "the child must be registered BEFORE it is spawned — a child that fails in the \
             window between the two is otherwise unregistered, unreachable, and silent (#1082)"
        );
        assert!(
            src.contains("manager.set_join_handle(&agent_id, handle)"),
            "the handle must be installed on the early entry after the spawn (#1082)"
        );
        assert_eq!(
            src.matches("manager.insert(SubAgent {").count(),
            1,
            "exactly one registration — a second insert after the spawn would overwrite the \
             terminal state a fast child had already reached (#1082)"
        );
    }
}
// ─── Mid-round steering (#1121) ───────────────────────────────────────────

/// The steering verb — `send_input` until the 2026-11-30 surface collapse,
/// `tell` since — used to reach only a PARKED child. The receiver it writes into
/// was drained at exactly one place — the parked branch of the run loop — which
/// a child still working through its tool loop never enters. The fix gives the
/// child's `AgentService` a `message_queue_callback` that drains the SAME
/// channel between tool iterations, and puts the parked branch behind the same
/// lock so one receiver is never read from two places at once.
mod mid_round_steering {
    use crate::brain::agent::service::{
        AgentService, MessageQueueCallback, PushOrigin, QueuedUserMessage,
    };
    use crate::brain::provider::{
        ContentBlock, ContentDelta, LLMRequest, LLMResponse, MessageDelta, Provider,
        ProviderStream, Role, StopReason, StreamEvent, StreamMessage, TokenUsage,
    };
    use crate::brain::tools::subagent::{SubAgent, SubAgentManager, TellTool};
    use crate::brain::tools::{Tool, ToolExecutionContext, ToolRegistry};
    use crate::db::Database;
    use crate::services::{ServiceContext, SessionService};
    use crate::tests::agent_service_mocks::MockTool;
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;
    use uuid::Uuid;

    /// The child's steering channel, wrapped exactly as the host half wraps it
    /// (`subagent_host::spawn` / `subagent_host::resume_run`): one receiver behind
    /// one lock, shared by the parked branch and the queue callback.
    #[allow(clippy::type_complexity)]
    fn child_channel() -> (
        mpsc::UnboundedSender<String>,
        Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        (tx, Arc::new(tokio::sync::Mutex::new(rx)))
    }

    /// The callback the child's `AgentService` is built with — the closure body
    /// `subagent_host::spawn` and `subagent_host::resume_run` install (#1121).
    /// `try_lock`, never `lock().await`: it runs inside the child's tool loop
    /// and must not block.
    fn queue_callback(
        rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,
        child_session_id: Uuid,
    ) -> MessageQueueCallback {
        Arc::new(move |session_id: Uuid| {
            let rx = rx.clone();
            Box::pin(async move {
                if session_id != child_session_id {
                    return None;
                }
                let mut guard = rx.try_lock().ok()?;
                let text = guard.try_recv().ok()?;
                Some(QueuedUserMessage {
                    context_text: text.clone(),
                    display_text: text,
                    origin: PushOrigin::Ingress,
                    bg_meta: None,
                    history_text: None,
                })
            })
        })
    }

    #[derive(Default)]
    struct SteeringState {
        /// Whether the parent has already steered this child.
        sent: bool,
        /// Set once a later request carries the marker — the child saw it.
        seen: Option<String>,
        /// `ToolResult::success` of the `tell` call.
        send_ok: Option<bool>,
        /// How many model completions the loop has made.
        rounds: usize,
    }

    /// A provider that drives the child's tool loop through several iterations,
    /// steers the child with the REAL `TellTool` at the first tool
    /// boundary, and then checks whether the marker shows up in a later
    /// request's messages. That is the child observing the steer, and it can
    /// only have arrived through the queue callback — the marker is minted at
    /// runtime and appears in no prompt.
    struct SteeringProvider {
        state: Mutex<SteeringState>,
        manager: Arc<SubAgentManager>,
        agent_id: String,
        parent: Uuid,
        marker: String,
    }

    impl SteeringProvider {
        fn text_of(request: &LLMRequest) -> String {
            let mut out = String::new();
            for m in &request.messages {
                for b in &m.content {
                    if let ContentBlock::Text { text } = b {
                        out.push_str(text);
                        out.push('\n');
                    }
                }
            }
            out
        }

        fn has_tool_result(request: &LLMRequest) -> bool {
            request.messages.iter().any(|m| {
                m.content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
            })
        }

        fn tool_use(id: &str) -> LLMResponse {
            LLMResponse {
                id: id.to_string(),
                model: "mock-model".to_string(),
                resolved_model: None,
                content: vec![
                    ContentBlock::Text {
                        text: "Working on it.".to_string(),
                    },
                    ContentBlock::ToolUse {
                        id: format!("{id}-tool"),
                        name: "test_tool".to_string(),
                        input: serde_json::json!({"message": "step"}),
                    },
                ],
                stop_reason: Some(StopReason::ToolUse),
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 20,
                    ..Default::default()
                },
                streaming_active_secs: None,
                tool_text_leak: false,
            }
        }

        fn final_text() -> LLMResponse {
            LLMResponse {
                id: "final".to_string(),
                model: "mock-model".to_string(),
                resolved_model: None,
                content: vec![ContentBlock::Text {
                    text: "Done.".to_string(),
                }],
                stop_reason: Some(StopReason::EndTurn),
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 20,
                    ..Default::default()
                },
                streaming_active_secs: None,
                tool_text_leak: false,
            }
        }
    }

    #[async_trait]
    impl Provider for SteeringProvider {
        async fn complete(
            &self,
            request: LLMRequest,
        ) -> crate::brain::provider::Result<LLMResponse> {
            // Steer at the FIRST tool boundary: the loop has already executed a
            // tool and is between iterations, which is exactly the window that
            // used to swallow the message. Keyed on the request CONTENT rather
            // than a call counter, so any incidental completion (a title, a
            // summary) cannot desynchronise it.
            let steer_now = {
                let st = self.state.lock().unwrap();
                Self::has_tool_result(&request) && !st.sent
            };
            if steer_now {
                self.state.lock().unwrap().sent = true;
                // Two args, and the registry is genuinely unused here: the
                // child is Running, so `tell` takes the deliver branch and
                // never reaches `resume_child`. It is constructed fresh rather
                // than held on the provider so this fixture cannot drift from
                // the real ctor's arity.
                let tool = TellTool::new(self.manager.clone(), Arc::new(ToolRegistry::new()));
                let mut ctx = ToolExecutionContext::new(self.parent)
                    .with_working_directory(std::path::PathBuf::from("/tmp"))
                    .with_auto_approve(true);
                ctx.timeout_secs = 30;
                let result = tool
                    .execute(
                        serde_json::json!({"agent_id": self.agent_id, "text": self.marker}),
                        &ctx,
                    )
                    .await
                    .expect("tell must not error against a live child");
                self.state.lock().unwrap().send_ok = Some(result.success);
            }

            let text = Self::text_of(&request);
            let mut st = self.state.lock().unwrap();
            if st.sent && st.seen.is_none() && text.contains(&self.marker) {
                st.seen = Some(self.marker.clone());
            }
            st.rounds += 1;
            // THREE tool rounds, then a final answer: the steer is fired after
            // the first of them, so the child has to survive at least two more
            // iteration boundaries to show it received anything.
            let done = st.rounds >= 4;
            drop(st);

            Ok(if done {
                Self::final_text()
            } else {
                Self::tool_use(&format!("resp-{}", text.len()))
            })
        }

        async fn stream(
            &self,
            request: LLMRequest,
        ) -> crate::brain::provider::Result<ProviderStream> {
            let response = self.complete(request).await?;
            let mut events = vec![Ok(StreamEvent::MessageStart {
                message: StreamMessage {
                    id: response.id.clone(),
                    model: response.model.clone(),
                    role: Role::Assistant,
                    usage: response.usage,
                },
            })];
            for (i, block) in response.content.iter().enumerate() {
                match block {
                    ContentBlock::Text { text } => {
                        events.push(Ok(StreamEvent::ContentBlockStart {
                            index: i,
                            content_block: ContentBlock::Text {
                                text: String::new(),
                            },
                        }));
                        events.push(Ok(StreamEvent::ContentBlockDelta {
                            index: i,
                            delta: ContentDelta::TextDelta { text: text.clone() },
                        }));
                    }
                    ContentBlock::ToolUse { id, name, input } => {
                        events.push(Ok(StreamEvent::ContentBlockStart {
                            index: i,
                            content_block: ContentBlock::ToolUse {
                                id: id.clone(),
                                name: name.clone(),
                                input: serde_json::Value::Object(Default::default()),
                            },
                        }));
                        events.push(Ok(StreamEvent::ContentBlockDelta {
                            index: i,
                            delta: ContentDelta::InputJsonDelta {
                                partial_json: serde_json::to_string(input).unwrap_or_default(),
                            },
                        }));
                    }
                    other => {
                        events.push(Ok(StreamEvent::ContentBlockStart {
                            index: i,
                            content_block: other.clone(),
                        }));
                    }
                }
                events.push(Ok(StreamEvent::ContentBlockStop { index: i }));
            }
            events.push(Ok(StreamEvent::MessageDelta {
                delta: MessageDelta {
                    stop_reason: response.stop_reason,
                    stop_sequence: None,
                },
                usage: response.usage,
            }));
            events.push(Ok(StreamEvent::MessageStop));
            Ok(Box::pin(futures::stream::iter(events)))
        }

        fn name(&self) -> &str {
            "steering-mock"
        }

        fn default_model(&self) -> &str {
            "mock-model"
        }

        fn supported_models(&self) -> Vec<String> {
            vec!["mock-model".to_string()]
        }

        fn context_window(&self, _model: &str) -> Option<u32> {
            Some(4096)
        }

        fn calculate_cost(&self, _model: &str, _input: u32, _output: u32) -> f64 {
            0.001
        }
    }

    /// THE regression (#1121): `tell` must reach a child that is
    /// MID-ROUND, not only one that has already parked.
    ///
    /// A real `AgentService` runs a real tool loop whose queue callback drains
    /// the child's steering channel. The parent steers with the real
    /// `TellTool` at the first tool boundary, and the child is asserted to
    /// have seen the marker in a later request. The marker is minted at runtime,
    /// so it exists in no prompt, fixture or assertion string — a match can only
    /// come from the steer.
    #[tokio::test]
    async fn tell_reaches_a_child_mid_round() {
        let db = Database::connect_in_memory().await.unwrap();
        db.run_migrations().await.unwrap();
        let context = ServiceContext::new(db.pool().clone());

        let session_service = SessionService::new(context.clone());
        let session = session_service
            .create_session(Some("Mid-round steering".to_string()))
            .await
            .unwrap();
        let child_session_id = session.id;
        // The ownership gate compares the caller against the child's parent,
        // so the child is its own parent here.
        let parent = child_session_id;

        // The roster entry is what `tell` writes into; the callback is what the
        // child's engine drains between iterations. Both read the ONE receiver,
        // exactly as production wires them.
        let mgr = Arc::new(SubAgentManager::new());
        let (input_tx, rx) = child_channel();
        mgr.insert(SubAgent {
            input_tx: Some(input_tx),
            ..SubAgent::new(
                "a1".to_string(),
                "test".to_string(),
                child_session_id,
                parent,
            )
        });

        let marker = format!("steer-{}", Uuid::new_v4());
        let provider = Arc::new(SteeringProvider {
            state: Mutex::new(SteeringState::default()),
            manager: mgr,
            agent_id: "a1".to_string(),
            parent,
            marker: marker.clone(),
        });

        let registry = ToolRegistry::new();
        registry.register(Arc::new(MockTool));

        let agent_service = AgentService::new_for_test(provider.clone(), context)
            .await
            .with_tool_registry(Arc::new(registry))
            .with_auto_approve_tools(true)
            .with_message_queue_callback(Some(queue_callback(rx, child_session_id)));

        let response = agent_service
            .send_message_with_tools(child_session_id, "Use the test tool".to_string(), None)
            .await
            .unwrap();
        assert_eq!(response.content, "Done.");

        let st = provider.state.lock().unwrap();
        assert_eq!(
            st.send_ok,
            Some(true),
            "tell must accept a child that is mid-round"
        );
        assert!(
            st.rounds >= 4,
            "the child must have run at least three tool iterations plus the final answer, \
             got {}",
            st.rounds
        );
        assert_eq!(
            st.seen.as_deref(),
            Some(marker.as_str()),
            "the child never saw the marker it was steered with — a mid-round send is \
             being dropped (#1121)"
        );
    }

    /// The callback's contract in isolation: it drains exactly once and returns
    /// `None` on an empty channel; a foreign session id drains nothing; and it
    /// never blocks, because it runs inside the child's tool loop while the
    /// parked branch may hold the lock.
    #[tokio::test]
    async fn message_queue_callback_drains_the_input_channel() {
        let (tx, rx) = child_channel();
        let child_session_id = Uuid::new_v4();
        let cb = queue_callback(rx.clone(), child_session_id);

        tx.send("first".to_string()).unwrap();
        let delivered = cb(child_session_id)
            .await
            .expect("a queued message must be drained (#1121)");
        assert_eq!(delivered.display_text, "first");
        assert_eq!(delivered.context_text, "first");
        assert_eq!(delivered.origin, PushOrigin::Ingress);
        assert!(
            cb(child_session_id).await.is_none(),
            "a second invocation on an empty channel must return None"
        );

        tx.send("second".to_string()).unwrap();
        assert!(
            cb(Uuid::new_v4()).await.is_none(),
            "another session's drain must not touch this child's channel"
        );

        // Holding the lock (as the parked branch does across its `select`) must
        // make the callback defer, never wait.
        let held = rx.lock().await;
        let raced =
            tokio::time::timeout(std::time::Duration::from_millis(250), cb(child_session_id))
                .await
                .expect("the callback must not block on the parked branch's lock (#1121)");
        assert!(raced.is_none(), "a lost lock race defers by one iteration");
        drop(held);

        let later = cb(child_session_id)
            .await
            .expect("deferred, not lost — delivered on the retry");
        assert_eq!(later.display_text, "second");
    }

    /// Source-level, because the tests above build their own callback: they
    /// would still pass if production handed it a SECOND receiver instead of
    /// the shared one. The launch channel must be the locked `Arc`, the parked
    /// branch must take that same lock, and both host halves must install the
    /// callback.
    ///
    /// #1204 moved the parked branch into the shared run loop, so the lock is
    /// taken in ONE place and the two adapters only hand the `Arc` over. The
    /// pin follows it rather than being dropped: "one drain, one lock" is the
    /// property, and it is now enforced by there being one call site instead of
    /// two that must agree.
    #[test]
    fn both_drains_share_one_locked_receiver() {
        const LOOP_SRC: &str = include_str!("../brain/tools/subagent/child_run.rs");
        assert!(
            LOOP_SRC.contains(
                "pub input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,"
            ),
            "the launch channel must be shared behind a lock (#1121)"
        );
        assert!(
            LOOP_SRC.contains("let mut rx = input_rx.lock().await;"),
            "the parked branch must take that same lock (#1121)"
        );
        // One parked branch, one drain. A second `lock().await` in the loop is a
        // second reader of a single-consumer queue (#1121/#1204).
        assert_eq!(
            LOOP_SRC.matches("input_rx.lock().await").count(),
            1,
            "the run loop must take the input lock exactly once (#1121)"
        );

        // Both adapters hand their receiver to the loop, and neither drains it.
        for (name, src) in [
            (
                "subagent/spawn.rs",
                include_str!("../brain/tools/subagent/spawn.rs"),
            ),
            (
                "subagent/resume.rs",
                include_str!("../brain/tools/subagent/resume.rs"),
            ),
        ] {
            assert!(
                src.contains(
                    "pub input_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<String>>>,"
                ),
                "{name}: the adapter's spec must carry the shared locked channel (#1121)"
            );
            assert!(
                !src.contains("input_rx.lock().await"),
                "{name}: the adapter must NOT drain the queue itself — a second \
                 drain site is what let the two loops diverge (#1121/#1204)"
            );
        }

        for (name, src) in [
            (
                "subagent_host/spawn.rs",
                include_str!("../brain/tools/subagent_host/spawn.rs"),
            ),
            (
                "subagent_host/resume_run.rs",
                include_str!("../brain/tools/subagent_host/resume_run.rs"),
            ),
        ] {
            assert!(
                src.contains(".with_message_queue_callback(Some("),
                "{name}: the child engine must be built with the queue callback (#1121)"
            );
            assert!(
                src.contains("rx.try_lock().ok()?"),
                "{name}: the callback must never block inside the tool loop (#1121)"
            );
        }
    }
}
