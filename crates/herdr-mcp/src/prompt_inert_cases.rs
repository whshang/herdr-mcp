#[test]
fn compat_construction_leaves_stock_pending_notification_and_supersession_gap_alone() {
    let (db, seed) = task_registry("h3-inert");
    let store = seed.inner.store.clone().unwrap();
    let first = "dispatch:prompt:h3-active-first";
    let second = "dispatch:prompt:h3-active-later";
    let terminal = "dispatch:prompt:h3-terminal";
    register_pending_task(&seed, first, "child", "w1:p1", 10);
    let later = escalation_task(second, "child", PromptTaskLifecycle::AwaitingActivity, 0);
    seed.save_task(&later, Some("fp")).unwrap();
    let mut t = escalation_task(terminal, "elsewhere", PromptTaskLifecycle::Completed, 1000);
    t.notification_state = "pending".into();
    t.parent_target = Some("fixture-no-transport".into());
    seed.save_task(&t, Some("fp-end")).unwrap();
    let observe = || {
        store
            .lock()
            .unwrap()
            .operation_ledgers(PROMPT_TASK_OPERATION_KIND, 16)
            .unwrap()
    };
    let before = observe();
    assert_eq!(before.len(), 3);
    assert_ne!(
        seed.load_task(first)
            .unwrap()
            .unwrap()
            .steering_state
            .as_deref(),
        Some("superseded")
    );
    H3_PROMPT_CALLS.with(|a| a.set((0, 0, 0)));
    let prepared = InertPromptState::for_compat(store.clone());
    let calls = H3_PROMPT_CALLS.with(|a| a.get());
    let after = observe();
    assert_eq!(after.len(), before.len(), "unexpected insertion or removal");
    let changed = before
        .iter()
        .filter(|row| !after.contains(row))
        .map(|row| row.op_id.clone())
        .collect::<Vec<_>>();
    let result = (
        changed,
        calls,
        seed.load_task(terminal)
            .unwrap()
            .unwrap()
            .notification_state,
    );
    drop(prepared);
    drop(seed);
    drop(store);
    remove_task_db(&db);
    assert_eq!(
        result,
        (vec![], (0, 0, 0), "pending".into()),
        "changed rows and reconcile/notify/task attempts"
    );
}

#[test]
fn compat_construction_does_not_even_need_store_mutex_or_runtime_transport() {
    let (path, seed) = task_registry("h3-inert-no-lock");
    let owned = seed.inner.store.clone().unwrap();
    let held = owned.lock().unwrap();
    let another = owned.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let worker = std::thread::spawn(move || {
        let p = InertPromptState::for_compat(another);
        // Tests in this module can inspect the representation. Ordinary callers cannot.
        let local = p.inner.client.is_none()
            && p.inner.cache.is_none()
            && p.inner.core_socket_override.lock().unwrap().is_none()
            && !p.inner.core_sweeper_started.load(Ordering::SeqCst);
        tx.send(local).unwrap();
    });
    // Deadline is only a deadlock guard; release the lock before joining on failure.
    let constructed = rx.recv_timeout(std::time::Duration::from_secs(5));
    drop(held);
    worker.join().unwrap();
    drop(seed);
    drop(owned);
    remove_task_db(&path);
    assert_eq!(
        constructed,
        Ok(true),
        "construction waited for live store or acquired a runtime transport"
    );
}
