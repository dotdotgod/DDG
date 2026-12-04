use super::*;
use std::fs;

fn live_fixture(f: &Fixture, id: &str, generation: u64) -> PathBuf {
    let path = f.root.join("attachments/live").join(id).join(format!(
        "g{generation}/bat_00000000000000000000000000000000/01.png"
    ));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"test-only bytes").unwrap();
    path
}

#[tokio::test]
async fn compensate_spawn_token_revoke_does_not_cleanup_before_kill() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let tab = fixture_catalog().rooms[0].tabs[0].clone();
    let path = live_fixture(&f, PARENT, 1);
    let token = f.host.lock().tokens.issue(PARENT, 1).unwrap();
    let host = f.host.clone();
    let term = host.term().unwrap();
    let compensation = async {
        host.compensate_spawn(&term, &tab).await;
    };
    let core = async {
        let kill = f.expect("pty.kill").await;
        assert!(host.lock().tokens.verify(&token).is_err());
        assert!(path.exists());
        f.reply(kill, json!({"exit_code":0})).await;
    };
    tokio::join!(compensation, core);
    // Compensation is not one of the three attachment reap hooks.
    assert!(path.exists());
}

#[tokio::test]
async fn late_old_core_list_preserves_orphan_and_current_running_records() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let mut replacement = Fixture::new(fixture_catalog()).await;
    let orphan = live_fixture(&f, PARENT, 2);
    let running = live_fixture(&f, PARENT, 1);
    Arc::get_mut(&mut replacement.host.lock().term)
        .unwrap()
        .hello
        .boot_generation = 2;
    let host = f.host.clone();
    let old = host.term().unwrap();
    let gc = host.attachment_gc();
    let replace = async {
        let list = f.expect("pty.list").await;
        host.lock().term = replacement.host.term().unwrap();
        f.reply(list, json!({"ptys":[]})).await;
    };
    tokio::join!(gc, replace);
    assert!(orphan.exists() && running.exists());
    old.close();
    let gc = host.attachment_gc();
    let stable = async {
        let list = replacement.expect("pty.list").await;
        replacement.reply(list, json!({"ptys":[]})).await;
    };
    tokio::join!(gc, stable);
    assert!(!orphan.exists());
    assert!(running.exists());
}

#[tokio::test]
async fn gc_preserves_when_listing_fails_during_commit_or_handoff() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let orphan = live_fixture(&f, PARENT, 2);
    let host = f.host.clone();
    let denied_listing = async {
        let list = f.expect("pty.list").await;
        f.respond(Response::err(list.id, terminal_unavailable()))
            .await;
    };
    tokio::join!(host.attachment_gc(), denied_listing);
    assert!(orphan.exists());
    let raced_commit = async {
        let list = f.expect("pty.list").await;
        host.attachments.lock().as_mut().unwrap().revision += 1;
        f.reply(list, json!({"ptys":[]})).await;
    };
    tokio::join!(host.attachment_gc(), raced_commit);
    assert!(orphan.exists());
    let _handoff = host.reload_gate.write().await;
    // A blocked GC never asks the Core for a list.
    tokio::time::timeout(Duration::from_millis(100), host.attachment_gc())
        .await
        .unwrap();
    assert!(orphan.exists());
}

#[tokio::test]
async fn stable_gc_unlinks_symlink_without_touching_external_target() {
    let mut f = Fixture::new(fixture_catalog()).await;
    let orphan = live_fixture(&f, PARENT, 2);
    let outside = f.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("marker"), b"not managed").unwrap();
    std::os::unix::fs::symlink(&outside, orphan.with_file_name("link")).unwrap();
    let host = f.host.clone();
    let stable = async {
        let list = f.expect("pty.list").await;
        f.reply(list, json!({"ptys":[]})).await;
    };
    tokio::join!(host.attachment_gc(), stable);
    assert!(!orphan.exists());
    assert_eq!(fs::read(outside.join("marker")).unwrap(), b"not managed");
}
